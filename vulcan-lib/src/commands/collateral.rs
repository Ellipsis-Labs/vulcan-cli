//! Multicollateral helpers: asset resolution, exact amount conversion, cap
//! headroom, swap preflight, prebuilt-transaction validation and isolated
//! sweep planning.
//!
//! Everything here is pure (no network or RPC) so the safety-critical math
//! can be unit tested offline. Command modules fetch state and call in.

use crate::error::VulcanError;
use phoenix_rise::api::{PhoenixMetadata, SubaccountState, Trader};
use phoenix_rise::core::{PhoenixTxBuilder, SpotSweepOptions};
use phoenix_rise::ix::prelude::{SpotCollateralToken, WithdrawNativeSolAction};
use phoenix_rise::math::{
    is_collateral_swap_allowed, project_collateral_swap, spot_collateral_headroom, CollateralSwap,
    CollateralSwapAsset, SignedQuoteLots, SpotCollateralCaps, SpotCollateralHeadroomParams,
    TraderPortfolio, NATIVE_SOL_ASSET_INDEX,
};
use phoenix_rise::types::prelude::{CollateralAssetMetadata, SpotAssetConfig, SwapAsset};
use serde::Serialize;
use solana_pubkey::Pubkey;
use std::str::FromStr;

/// Quote (USDC) decimals: 1 USDC = 1_000_000 quote lots.
pub const USDC_DECIMALS: u32 = 6;

/// Lamports kept in the wallet on a native SOL deposit for transaction fees
/// and the rent of any accounts the deposit creates.
pub const NATIVE_SOL_FEE_RESERVE_LAMPORTS: u64 = 10_000_000;

// ── Asset resolution ────────────────────────────────────────────────────

/// How a collateral asset is held and moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollateralKind {
    /// Canonical quote collateral (USDC deposits via Ember).
    Usdc,
    /// Native SOL, held as lamports in the trader account.
    NativeSol,
    /// SPL token held in the trader wallet PDA's custody ATA.
    Spl { mint: Pubkey },
}

/// A resolved collateral asset.
#[derive(Debug, Clone)]
pub struct CollateralAsset {
    pub symbol: String,
    /// Spot asset index; `None` for USDC.
    pub asset_index: Option<u32>,
    pub decimals: u32,
    pub kind: CollateralKind,
    /// Registry config; `None` for USDC.
    pub spot: Option<SpotAssetConfig>,
}

impl CollateralAsset {
    pub fn usdc() -> Self {
        Self {
            symbol: "USDC".to_string(),
            asset_index: None,
            decimals: USDC_DECIMALS,
            kind: CollateralKind::Usdc,
            spot: None,
        }
    }

    pub fn is_usdc(&self) -> bool {
        self.kind == CollateralKind::Usdc
    }

    /// Spot token for the SDK builders; `None` for USDC.
    pub fn token(&self) -> Option<SpotCollateralToken> {
        match self.kind {
            CollateralKind::Usdc => None,
            CollateralKind::NativeSol => Some(SpotCollateralToken::NativeSol),
            CollateralKind::Spl { mint } => Some(SpotCollateralToken::Spl { mint }),
        }
    }

    /// Spot token, or a validation error for USDC.
    pub fn require_token(&self) -> Result<SpotCollateralToken, VulcanError> {
        self.token().ok_or_else(|| {
            VulcanError::validation(
                "SPOT_ASSET_REQUIRED",
                "this operation needs a spot collateral asset, not USDC",
            )
        })
    }

    pub fn swap_asset(&self) -> SwapAsset {
        match self.kind {
            CollateralKind::Usdc => SwapAsset::Quote,
            CollateralKind::NativeSol => SwapAsset::Sol,
            CollateralKind::Spl { mint } => SwapAsset::Spot(mint.to_string()),
        }
    }

    pub fn swap_side(&self) -> CollateralSwapAsset {
        match self.asset_index {
            None => CollateralSwapAsset::Quote,
            Some(asset_index) => CollateralSwapAsset::Spot { asset_index },
        }
    }

    pub fn is_active(&self) -> bool {
        self.spot.as_ref().map(|s| s.is_active).unwrap_or(true)
    }

    pub fn caps(&self) -> Option<SpotCollateralCaps> {
        self.spot.as_ref().map(|spot| SpotCollateralCaps {
            max_per_trader_balance: spot.max_per_trader_balance.into(),
            max_global_balance: spot.max_global_balance.into(),
            curr_global_balance: spot.curr_global_balance.into(),
        })
    }
}

fn is_usdc_symbol(symbol: &str) -> bool {
    matches!(symbol.to_ascii_uppercase().as_str(), "USDC" | "QUOTE")
}

/// Resolve a user-supplied collateral symbol against the collateral registry.
/// `USDC` (or `QUOTE`) resolves without the registry. Matching is
/// case-insensitive on the registry symbol and its display symbol.
pub fn resolve_collateral_asset(
    symbol: &str,
    assets: &[CollateralAssetMetadata],
) -> Result<CollateralAsset, VulcanError> {
    let wanted = symbol.trim();
    if wanted.is_empty() {
        return Err(VulcanError::validation(
            "UNKNOWN_COLLATERAL_ASSET",
            "collateral asset symbol is empty",
        ));
    }
    if is_usdc_symbol(wanted) {
        return Ok(CollateralAsset::usdc());
    }
    let entry = assets
        .iter()
        .find(|asset| {
            asset.symbol.eq_ignore_ascii_case(wanted)
                || asset
                    .metadata
                    .as_ref()
                    .and_then(|m| m.display_symbol.as_deref())
                    .is_some_and(|d| d.eq_ignore_ascii_case(wanted))
        })
        .ok_or_else(|| {
            let known: Vec<&str> = assets.iter().map(|a| a.symbol.as_str()).collect();
            VulcanError::validation(
                "UNKNOWN_COLLATERAL_ASSET",
                format!(
                    "'{wanted}' is not an accepted collateral asset. Accepted: USDC{}{}",
                    if known.is_empty() { "" } else { ", " },
                    known.join(", ")
                ),
            )
        })?;
    collateral_asset_from_metadata(entry)
}

pub fn collateral_asset_from_metadata(
    entry: &CollateralAssetMetadata,
) -> Result<CollateralAsset, VulcanError> {
    let spot = entry.spot.clone().ok_or_else(|| {
        VulcanError::validation(
            "UNKNOWN_COLLATERAL_ASSET",
            format!("'{}' has no spot collateral config", entry.symbol),
        )
    })?;
    let asset_index = u32::try_from(entry.asset_index).map_err(|_| {
        VulcanError::api(
            "SPOT_COLLATERAL_METADATA_INVALID",
            format!("asset index {} out of range", entry.asset_index),
        )
    })?;
    let kind = match spot.mint.as_deref() {
        None => CollateralKind::NativeSol,
        Some(mint) => CollateralKind::Spl {
            mint: Pubkey::from_str(mint).map_err(|e| {
                VulcanError::api(
                    "SPOT_COLLATERAL_METADATA_INVALID",
                    format!("invalid mint for {}: {e}", entry.symbol),
                )
            })?,
        },
    };
    if kind == CollateralKind::NativeSol && asset_index != NATIVE_SOL_ASSET_INDEX {
        return Err(VulcanError::api(
            "SPOT_COLLATERAL_METADATA_INVALID",
            format!(
                "{} has no mint but asset index {asset_index:#x} is not native SOL",
                entry.symbol
            ),
        ));
    }
    Ok(CollateralAsset {
        symbol: entry.symbol.clone(),
        asset_index: Some(asset_index),
        decimals: entry.decimals,
        kind,
        spot: Some(spot),
    })
}

// ── Registry listing ────────────────────────────────────────────────────

/// One accepted collateral asset, as listed by `vulcan margin assets`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CollateralAssetRow {
    pub symbol: String,
    /// Hex asset index; `None` for USDC.
    pub asset_index: Option<String>,
    /// `usdc`, `native` or `spl`.
    pub kind: String,
    pub mint: Option<String>,
    pub decimals: u32,
    pub is_active: bool,
    /// Margin discount at zero global balance, in bps.
    pub min_margin_discount_bps: u32,
    /// Margin discount at the global cap, in bps.
    pub max_margin_discount_bps: u32,
    /// Share of value counted toward margin at the current global balance
    /// (linear between the two discounts), in bps.
    pub current_ltv_bps: u32,
    pub max_per_trader_balance: Option<String>,
    pub global_cap: Option<String>,
    pub global_balance: Option<String>,
    /// Remaining exchange-wide cap.
    pub global_remaining: Option<String>,
    /// Most a trader holding none of the asset can deposit before any lands
    /// uncounted (`spot_collateral_headroom`).
    pub new_trader_headroom: Option<String>,
    /// `quote`, `perp:<SYMBOL>`, `oracle`, or `unpriced`.
    pub pricing: String,
    pub oracle_last_update_slot: Option<u64>,
}

/// Retained value share in bps at the current global balance.
pub fn current_ltv_bps(spot: &SpotAssetConfig) -> u32 {
    let max_global = u64::from(spot.max_global_balance);
    let curr = u64::from(spot.curr_global_balance).min(max_global);
    let (min_d, max_d) = (
        u128::from(spot.min_margin_discount_bps),
        u128::from(spot.max_margin_discount_bps),
    );
    let discount = if max_global == 0 {
        max_d
    } else {
        min_d + (max_d.saturating_sub(min_d)) * u128::from(curr) / u128::from(max_global)
    };
    10_000u32.saturating_sub(u32::try_from(discount).unwrap_or(u32::MAX))
}

/// Table rows for the collateral registry, USDC first.
pub fn collateral_asset_rows(assets: &[CollateralAssetMetadata]) -> Vec<CollateralAssetRow> {
    let mut rows = vec![CollateralAssetRow {
        symbol: "USDC".to_string(),
        asset_index: None,
        kind: "usdc".to_string(),
        mint: None,
        decimals: USDC_DECIMALS,
        is_active: true,
        min_margin_discount_bps: 0,
        max_margin_discount_bps: 0,
        current_ltv_bps: 10_000,
        max_per_trader_balance: None,
        global_cap: None,
        global_balance: None,
        global_remaining: None,
        new_trader_headroom: None,
        pricing: "quote".to_string(),
        oracle_last_update_slot: None,
    }];
    for asset in assets {
        let Some(spot) = asset.spot.as_ref() else {
            continue;
        };
        let ui = |v: u64| Some(atoms_to_ui_string(v, asset.decimals));
        let caps = SpotCollateralCaps {
            max_per_trader_balance: spot.max_per_trader_balance.into(),
            max_global_balance: spot.max_global_balance.into(),
            curr_global_balance: spot.curr_global_balance.into(),
        };
        let headroom = spot_collateral_headroom(&SpotCollateralHeadroomParams {
            caps,
            trader_balance: 0,
            trader_max_balance: None,
            trader_sync_delta: 0,
        });
        let pricing = match (&spot.perp_market_symbol, &spot.oracle_price) {
            (Some(symbol), _) => format!("perp:{symbol}"),
            (None, Some(_)) => "oracle".to_string(),
            (None, None) => "unpriced".to_string(),
        };
        rows.push(CollateralAssetRow {
            symbol: asset.symbol.clone(),
            asset_index: Some(format!("{:#x}", asset.asset_index)),
            kind: if spot.mint.is_some() { "spl" } else { "native" }.to_string(),
            mint: spot.mint.clone(),
            decimals: asset.decimals,
            is_active: spot.is_active,
            min_margin_discount_bps: spot.min_margin_discount_bps,
            max_margin_discount_bps: spot.max_margin_discount_bps,
            current_ltv_bps: current_ltv_bps(spot),
            max_per_trader_balance: ui(caps.max_per_trader_balance),
            global_cap: ui(caps.max_global_balance),
            global_balance: ui(caps.curr_global_balance),
            global_remaining: ui(global_cap_remaining(spot)),
            new_trader_headroom: ui(headroom),
            pricing,
            oracle_last_update_slot: spot
                .oracle_price
                .as_ref()
                .and_then(|p| p.last_update_slot)
                .map(u64::from),
        });
    }
    rows
}

// ── Exact amount conversion ─────────────────────────────────────────────

/// Convert a UI amount (e.g. `0.1` SOL) to integer atoms at `decimals`
/// without floating-point rounding: the shortest round-trip decimal form of
/// the `f64` is parsed digit by digit. Rejects non-finite, non-positive,
/// over-precise, zero-atom and overflowing amounts.
pub fn ui_amount_to_atoms(amount: f64, decimals: u32) -> Result<u64, VulcanError> {
    if !amount.is_finite() || amount <= 0.0 {
        return Err(VulcanError::validation(
            "INVALID_AMOUNT",
            format!("amount must be a positive finite number, got {amount}"),
        ));
    }
    // Rust's `Display` for f64 prints the shortest round-trip decimal and
    // never uses exponent notation.
    decimal_str_to_atoms(&format!("{amount}"), decimals)
}

/// Exact decimal-string to atoms conversion. See [`ui_amount_to_atoms`].
pub fn decimal_str_to_atoms(value: &str, decimals: u32) -> Result<u64, VulcanError> {
    let invalid = || {
        VulcanError::validation(
            "INVALID_AMOUNT",
            format!("'{value}' is not a valid positive decimal amount"),
        )
    };
    let value = value.trim();
    let (int_part, frac_part) = value.split_once('.').unwrap_or((value, ""));
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let decimals_usize = decimals as usize;
    let (kept, dropped) = if frac_part.len() > decimals_usize {
        frac_part.split_at(decimals_usize)
    } else {
        (frac_part, "")
    };
    if dropped.bytes().any(|b| b != b'0') {
        return Err(VulcanError::validation(
            "AMOUNT_PRECISION_EXCEEDED",
            format!("{value} has more than {decimals} decimal places for this asset"),
        ));
    }
    let overflow = || {
        VulcanError::validation(
            "AMOUNT_OVERFLOW",
            format!("{value} is too large for this asset"),
        )
    };
    let scale = 10u128.checked_pow(decimals).ok_or_else(overflow)?;
    let int_val: u128 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().map_err(|_| overflow())?
    };
    let frac_val: u128 = if kept.is_empty() {
        0
    } else {
        let padded = format!("{kept:0<width$}", width = decimals_usize);
        padded.parse().map_err(|_| invalid())?
    };
    let atoms = int_val
        .checked_mul(scale)
        .and_then(|v| v.checked_add(frac_val))
        .ok_or_else(overflow)?;
    let atoms = u64::try_from(atoms).map_err(|_| overflow())?;
    if atoms == 0 {
        return Err(VulcanError::validation(
            "AMOUNT_TOO_SMALL",
            format!("{value} rounds to 0 atoms"),
        ));
    }
    Ok(atoms)
}

/// Format atoms as a UI decimal string, trimming trailing zeros.
pub fn atoms_to_ui_string(atoms: u64, decimals: u32) -> String {
    if decimals == 0 {
        return atoms.to_string();
    }
    let scale = 10u128.pow(decimals);
    let atoms = u128::from(atoms);
    let frac = format!("{:0width$}", atoms % scale, width = decimals as usize);
    let frac = frac.trim_end_matches('0');
    if frac.is_empty() {
        (atoms / scale).to_string()
    } else {
        format!("{}.{}", atoms / scale, frac)
    }
}

// ── Cap headroom ────────────────────────────────────────────────────────

/// A deposit (or transfer-in) amount checked against spot collateral caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HeadroomCheck {
    /// Atoms that can be credited before any land uncounted.
    pub headroom_atoms: u64,
    pub requested_atoms: u64,
    /// True when `requested_atoms` exceeds the headroom.
    pub exceeds_cap: bool,
}

/// Check `amount` against an asset's per-trader and global caps.
/// `trader_sync_delta` is the pending reconciliation (0 when the custody
/// balance equals the accounted balance, which is the normal state).
pub fn check_deposit_headroom(
    caps: SpotCollateralCaps,
    trader_balance: u64,
    trader_max_balance: Option<u64>,
    trader_sync_delta: i128,
    amount: u64,
) -> HeadroomCheck {
    let headroom = spot_collateral_headroom(&SpotCollateralHeadroomParams {
        caps,
        trader_balance,
        trader_max_balance,
        trader_sync_delta,
    });
    HeadroomCheck {
        headroom_atoms: headroom,
        requested_atoms: amount,
        exceeds_cap: amount > headroom,
    }
}

/// Error when a deposit would land partly uncounted (no margin value).
pub fn require_headroom(check: &HeadroomCheck, asset: &CollateralAsset) -> Result<(), VulcanError> {
    if check.exceeds_cap {
        return Err(VulcanError::validation(
            "SPOT_COLLATERAL_CAP_EXCEEDED",
            format!(
                "{} {} exceeds the remaining collateral cap of {} {}; the excess would be uncounted (no margin value). Reduce the amount.",
                atoms_to_ui_string(check.requested_atoms, asset.decimals),
                asset.symbol,
                atoms_to_ui_string(check.headroom_atoms, asset.decimals),
                asset.symbol
            ),
        ));
    }
    Ok(())
}

/// Remaining global cap for an asset (`max_global - curr_global`).
pub fn global_cap_remaining(spot: &SpotAssetConfig) -> u64 {
    u64::from(spot.max_global_balance).saturating_sub(u64::from(spot.curr_global_balance))
}

/// The wallet must keep a fee reserve after a native SOL deposit.
pub fn check_native_sol_wallet_balance(
    wallet_lamports: u64,
    deposit_lamports: u64,
    reserve_lamports: u64,
) -> Result<(), VulcanError> {
    let needed = deposit_lamports.saturating_add(reserve_lamports);
    if wallet_lamports < needed {
        return Err(VulcanError::validation(
            "INSUFFICIENT_WALLET_BALANCE",
            format!(
                "wallet holds {} SOL; depositing {} SOL needs {} SOL including a {} SOL fee reserve",
                atoms_to_ui_string(wallet_lamports, 9),
                atoms_to_ui_string(deposit_lamports, 9),
                atoms_to_ui_string(needed, 9),
                atoms_to_ui_string(reserve_lamports, 9),
            ),
        ));
    }
    Ok(())
}

/// The wallet's token account must hold the SPL deposit amount.
pub fn check_wallet_token_balance(
    asset: &CollateralAsset,
    wallet_atoms: u64,
    amount: u64,
) -> Result<(), VulcanError> {
    if wallet_atoms < amount {
        return Err(VulcanError::validation(
            "INSUFFICIENT_WALLET_BALANCE",
            format!(
                "wallet holds {} {}; cannot deposit {}",
                atoms_to_ui_string(wallet_atoms, asset.decimals),
                asset.symbol,
                atoms_to_ui_string(amount, asset.decimals)
            ),
        ));
    }
    Ok(())
}

/// A subaccount's accounted balance and effective cap for one spot asset.
pub fn subaccount_spot_balance(
    subaccount: Option<&SubaccountState>,
    asset_index: u32,
) -> (u64, Option<u64>) {
    subaccount
        .and_then(|s| s.spot_collaterals.get(&asset_index))
        .map(|spot| (spot.balance, spot.max_balance))
        .unwrap_or((0, None))
}

// ── Withdraw actions ────────────────────────────────────────────────────

/// Margin-checked withdrawal of accounted collateral, leaving any uncounted
/// excess for `sweep-excess`.
pub fn spot_withdraw_action(amount_atoms: u64) -> WithdrawNativeSolAction {
    WithdrawNativeSolAction::WithoutExcess {
        amount: amount_atoms,
    }
}

/// Reject a spot withdrawal above the margin-allowed maximum.
pub fn check_spot_withdrawable(
    asset: &CollateralAsset,
    amount: u64,
    max_withdrawable: u64,
) -> Result<(), VulcanError> {
    if amount > max_withdrawable {
        return Err(VulcanError::validation(
            "INSUFFICIENT_WITHDRAWABLE",
            format!(
                "requested {} {} but at most {} {} is withdrawable under margin",
                atoms_to_ui_string(amount, asset.decimals),
                asset.symbol,
                atoms_to_ui_string(max_withdrawable, asset.decimals),
                asset.symbol
            ),
        ));
    }
    Ok(())
}

// ── Isolated funding ────────────────────────────────────────────────────

/// Fund an isolated order by moving exactly `amount` of a spot asset from
/// cross margin (exact atoms, no float rounding).
pub fn spot_isolated_collateral_flow(
    asset: &CollateralAsset,
    amount: f64,
) -> Result<phoenix_rise::ix::prelude::IsolatedCollateralFlow, VulcanError> {
    let token = asset.require_token()?;
    let amount = ui_amount_to_atoms(amount, asset.decimals)?;
    Ok(
        phoenix_rise::ix::prelude::IsolatedCollateralFlow::TransferSpotFromCrossMargin {
            token,
            amount,
        },
    )
}

// ── Swap preflight ──────────────────────────────────────────────────────

/// Unsettled funding across a subaccount's positions. Funding settles
/// before a swap, so it adds to the quote balance available as input.
pub fn subaccount_unsettled_funding(subaccount: &SubaccountState) -> SignedQuoteLots {
    let total: i128 = subaccount
        .positions
        .values()
        .map(|p| i128::from(p.unsettled_funding_quote_lots))
        .sum();
    SignedQuoteLots::new(total.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
}

/// Outcome of the local swap margin check.
#[derive(Debug, Clone, Serialize)]
pub struct SwapPreflight {
    pub allowed: bool,
    pub amount_in_atoms: u64,
    pub min_amount_out_atoms: u64,
    /// Output credited after destination caps.
    pub credited_out_atoms: u64,
    pub reason: Option<String>,
}

/// Project a collateral swap on the cross-margin portfolio and run the
/// protocol's margin-transition and locked-reserve checks.
pub fn swap_preflight(
    portfolio: &TraderPortfolio,
    subaccount: &SubaccountState,
    metadata: &PhoenixMetadata,
    input: &CollateralAsset,
    output: &CollateralAsset,
    amount_in_atoms: u64,
    min_amount_out_atoms: u64,
) -> Result<SwapPreflight, VulcanError> {
    let output_index_price = output
        .asset_index
        .and_then(|idx| metadata.spot_collateral_input(idx, 0))
        .and_then(|input| input.price);
    let output_trader_max_balance = output
        .asset_index
        .and_then(|idx| subaccount_spot_balance(Some(subaccount), idx).1);
    let swap = CollateralSwap {
        input: input.swap_side(),
        output: output.swap_side(),
        amount_in: amount_in_atoms,
        min_amount_out: min_amount_out_atoms,
        unsettled_funding: subaccount_unsettled_funding(subaccount),
        output_trader_max_balance,
        output_index_price,
    };
    let mut result = SwapPreflight {
        allowed: false,
        amount_in_atoms,
        min_amount_out_atoms,
        credited_out_atoms: 0,
        reason: None,
    };
    let projected =
        match project_collateral_swap(portfolio, &swap, metadata.spot_collateral_params()) {
            Ok(projected) => projected,
            Err(err) => {
                result.reason = Some(err.to_string());
                return Ok(result);
            }
        };
    result.credited_out_atoms = credited_output(portfolio, &projected, output);
    let before = portfolio
        .compute_margin(metadata)
        .map_err(|e| VulcanError::api("SWAP_PREFLIGHT_FAILED", e.to_string()))?;
    let after = projected
        .compute_margin(metadata)
        .map_err(|e| VulcanError::api("SWAP_PREFLIGHT_FAILED", e.to_string()))?;
    match is_collateral_swap_allowed(&before, &after) {
        Ok(true) => result.allowed = true,
        Ok(false) => {
            result.reason =
                Some("swap would breach margin-transition or locked-deposit rules".to_string())
        }
        Err(err) => result.reason = Some(format!("margin check failed: {err:?}")),
    }
    if result.allowed && result.credited_out_atoms < min_amount_out_atoms {
        result.allowed = false;
        result.reason = Some(format!(
            "destination cap would credit only {} of the {} minimum output; the rest would be uncounted",
            atoms_to_ui_string(result.credited_out_atoms, output.decimals),
            atoms_to_ui_string(min_amount_out_atoms, output.decimals)
        ));
    }
    Ok(result)
}

fn credited_output(
    before: &TraderPortfolio,
    after: &TraderPortfolio,
    output: &CollateralAsset,
) -> u64 {
    match output.asset_index {
        None => {
            let delta = i128::from(after.quote_lot_collateral.as_inner())
                - i128::from(before.quote_lot_collateral.as_inner());
            // Quote input never coexists with quote output (SameAsset), so
            // the delta is the credit.
            u64::try_from(delta.max(0)).unwrap_or(u64::MAX)
        }
        Some(idx) => {
            let bal = |p: &TraderPortfolio| {
                p.spot_collaterals
                    .iter()
                    .find(|s| s.asset_index == idx)
                    .map_or(0, |s| s.balance)
            };
            bal(after).saturating_sub(bal(before))
        }
    }
}

/// The server's protected minimum output must honour the requested slippage
/// against its own quote, and the debited input must not exceed the request.
pub fn check_swap_quote(
    requested_in_atoms: u64,
    debited_in_atoms: u64,
    expected_out_atoms: u64,
    min_out_atoms: u64,
    max_slippage_bps: u16,
) -> Result<(), VulcanError> {
    if debited_in_atoms > requested_in_atoms {
        return Err(VulcanError::api(
            "SWAP_TX_INVALID",
            format!(
                "swap would debit {debited_in_atoms} atoms, more than the requested {requested_in_atoms}"
            ),
        ));
    }
    if min_out_atoms == 0 || expected_out_atoms == 0 {
        return Err(VulcanError::api(
            "SWAP_TX_INVALID",
            "swap quote has a zero output",
        ));
    }
    let floor =
        u128::from(expected_out_atoms) * u128::from(10_000 - max_slippage_bps.min(10_000)) / 10_000;
    if u128::from(min_out_atoms) < floor {
        return Err(VulcanError::validation(
            "SWAP_SLIPPAGE_EXCEEDED",
            format!(
                "minimum output {min_out_atoms} is below the {max_slippage_bps} bps slippage floor {floor} of the quoted {expected_out_atoms}"
            ),
        ));
    }
    Ok(())
}

// ── Prebuilt (v0) transaction validation ────────────────────────────────

/// Decode a base64 wire transaction returned by the swap builder.
pub fn decode_versioned_transaction(
    b64: &str,
) -> Result<solana_sdk::transaction::VersionedTransaction, VulcanError> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| VulcanError::api("SWAP_TX_DECODE_FAILED", format!("base64: {e}")))?;
    bincode::deserialize(&bytes)
        .map_err(|e| VulcanError::api("SWAP_TX_DECODE_FAILED", format!("bincode: {e}")))
}

/// Check the envelope of a server-built transaction before signing it
/// verbatim: it must be a v0 message whose only required signer and fee
/// payer is `authority`. [`validate_swap_v0_transaction`] adds the
/// instruction-level checks for a collateral swap.
pub fn validate_prebuilt_transaction(
    tx: &solana_sdk::transaction::VersionedTransaction,
    authority: &Pubkey,
) -> Result<(), VulcanError> {
    use solana_sdk::message::VersionedMessage;
    let reject = |msg: String| VulcanError::api("SWAP_TX_INVALID", msg);
    if !matches!(tx.message, VersionedMessage::V0(_)) {
        return Err(reject("expected a v0 transaction message".to_string()));
    }
    let header = tx.message.header();
    if header.num_required_signatures != 1 {
        return Err(reject(format!(
            "transaction requires {} signers; Vulcan signs only with the wallet authority",
            header.num_required_signatures
        )));
    }
    if tx.signatures.len() != 1 {
        return Err(reject(format!(
            "transaction carries {} signature slots, expected 1",
            tx.signatures.len()
        )));
    }
    let payer = tx
        .message
        .static_account_keys()
        .first()
        .ok_or_else(|| reject("transaction has no account keys".to_string()))?;
    if payer != authority {
        return Err(reject(format!(
            "fee payer {payer} is not the wallet authority {authority}"
        )));
    }
    Ok(())
}

/// Ceiling on a swap's total priority fee unless the caller asked for more.
pub const MAX_SWAP_PRIORITY_FEE_LAMPORTS: u64 = 1_000_000;
/// Solana's per-transaction compute ceiling.
const MAX_TRANSACTION_COMPUTE_UNITS: u32 = 1_400_000;
/// Parrot staging program the swap builder uses for per-swap temp accounts.
pub const PARROT_PROGRAM_ID: Pubkey =
    solana_pubkey::pubkey!("PrtuqNtGg3ssmMP3mwj4cqzCm1yM69qdjexfgUQTqkL");
const PARROT_TEMP_ACCOUNT_SEED: &[u8] = b"temp-account-v1";
/// `sha256("global:create_temp_account")[..8]`.
const PARROT_CREATE_TEMP_ACCOUNT: [u8; 8] = [0x12, 0x74, 0xd8, 0xbc, 0x83, 0x89, 0xeb, 0x44];
/// `sha256("global:sweep_token_account")[..8]`.
const PARROT_SWEEP_TOKEN_ACCOUNT: [u8; 8] = [0xc5, 0x32, 0xbd, 0x09, 0xe5, 0x1a, 0xf5, 0xc7];
/// SPL Token `CloseAccount`.
const SPL_TOKEN_CLOSE_ACCOUNT: u8 = 9;
/// Associated Token Account `CreateIdempotent`.
const ATA_CREATE_IDEMPOTENT: u8 = 1;

/// Parrot temp token account for `(owner, mint)`.
pub fn parrot_temp_account(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[PARROT_TEMP_ACCOUNT_SEED, owner.as_ref(), mint.as_ref()],
        &PARROT_PROGRAM_ID,
    )
    .0
}

/// What a swap transaction must do, taken from the preflighted request and
/// quote.
#[derive(Debug, Clone)]
pub struct ExpectedSwap {
    pub authority: Pubkey,
    /// Cross-margin trader account the swap debits and credits.
    pub trader_pda: Pubkey,
    pub input: CollateralKind,
    pub output: CollateralKind,
    /// The preflighted input debit; the transaction may not debit more.
    pub amount_in_atoms: u64,
    /// The preflighted minimum output; the transaction may not accept less.
    pub min_amount_out_atoms: u64,
    /// Requested compute-unit price, which may raise the priority fee ceiling.
    pub compute_unit_price_micro_lamports: Option<u64>,
}

/// The Phoenix swap wrapper a pair must use and, where the wrapper has one,
/// its direction byte (0 = sell the non-quote leg, 1 = buy it).
fn expected_swap_wrapper(
    input: CollateralKind,
    output: CollateralKind,
) -> Result<(phoenix_rise::ix::PhoenixInstruction, Option<u8>), VulcanError> {
    use phoenix_rise::ix::PhoenixInstruction as P;
    use CollateralKind::{NativeSol, Spl, Usdc};
    Ok(match (input, output) {
        (NativeSol, Usdc) => (P::SwapNative, Some(0)),
        (Usdc, NativeSol) => (P::SwapNative, Some(1)),
        (Spl { .. }, Usdc) => (P::SwapSpotWithUsdc, Some(0)),
        (Usdc, Spl { .. }) => (P::SwapSpotWithUsdc, Some(1)),
        (Spl { .. }, NativeSol) => (P::SwapSpotWithSol, Some(0)),
        (NativeSol, Spl { .. }) => (P::SwapSpotWithSol, Some(1)),
        (Spl { .. }, Spl { .. }) => (P::SwapSpotWithSpot, None),
        _ => {
            return Err(VulcanError::validation(
                "SWAP_SAME_ASSET",
                "swap input and output must be different assets",
            ))
        }
    })
}

/// Expand a v0 message's lookup-table references against the fetched table
/// contents: loaded writable keys first, then loaded readonly keys.
pub fn resolve_lookup_addresses(
    message: &solana_sdk::message::v0::Message,
    tables: &[(Pubkey, Vec<Pubkey>)],
) -> Result<(Vec<Pubkey>, Vec<Pubkey>), VulcanError> {
    let reject = |msg: String| VulcanError::api("SWAP_TX_INVALID", msg);
    let mut writable = Vec::new();
    let mut readonly = Vec::new();
    for lookup in &message.address_table_lookups {
        let table = tables
            .iter()
            .find(|(key, _)| *key == lookup.account_key)
            .map(|(_, addresses)| addresses)
            .ok_or_else(|| reject(format!("lookup table {} not resolved", lookup.account_key)))?;
        let load = |indexes: &[u8], out: &mut Vec<Pubkey>| -> Result<(), VulcanError> {
            for &index in indexes {
                let key = table.get(usize::from(index)).ok_or_else(|| {
                    reject(format!(
                        "lookup table {} has no address at index {index}",
                        lookup.account_key
                    ))
                })?;
                out.push(*key);
            }
            Ok(())
        };
        load(&lookup.writable_indexes, &mut writable)?;
        load(&lookup.readonly_indexes, &mut readonly)?;
    }
    Ok((writable, readonly))
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    data.get(offset..offset + 8)
        .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("8-byte slice")))
}

/// Check every instruction of a server-built v0 swap transaction before
/// signing it. The message may contain only:
///
/// - at most one `SetComputeUnitLimit` and one `SetComputeUnitPrice`, with
///   the total priority fee under [`MAX_SWAP_PRIORITY_FEE_LAMPORTS`] or the
///   caller's requested price;
/// - an optional Phoenix `ReallocTrader` for `trader_pda`, paid by
///   `authority`;
/// - exactly one Phoenix swap wrapper matching the asset pair, signed by
///   `authority`, writing `trader_pda`, debiting no more than
///   `amount_in_atoms` and requiring at least `min_amount_out_atoms`;
/// - the builder's staging around the wrapper: Parrot `CreateTempAccount`
///   and SPL Token `CloseAccount` / Parrot `SweepTokenAccount` of the
///   authority's own temp accounts back to the authority, and idempotent ATA
///   creation paid by the authority for the authority or the trader's
///   Phoenix wallet.
///
/// Venue swaps run inside the wrapper by CPI, so no other top-level program
/// is allowed. `lookup_tables` holds the contents of every table the message
/// references, so the check is pure.
pub fn validate_swap_v0_transaction(
    tx: &solana_sdk::transaction::VersionedTransaction,
    lookup_tables: &[(Pubkey, Vec<Pubkey>)],
    expected: &ExpectedSwap,
) -> Result<(), VulcanError> {
    use phoenix_rise::ix::PhoenixInstruction as P;
    use solana_sdk::message::VersionedMessage;
    let reject = |msg: String| VulcanError::api("SWAP_TX_INVALID", msg);

    validate_prebuilt_transaction(tx, &expected.authority)?;
    let VersionedMessage::V0(message) = &tx.message else {
        return Err(reject("expected a v0 transaction message".to_string()));
    };
    let (loaded_writable, loaded_readonly) = resolve_lookup_addresses(message, lookup_tables)?;
    let static_len = message.account_keys.len();
    let keys: Vec<Pubkey> = message
        .account_keys
        .iter()
        .chain(&loaded_writable)
        .chain(&loaded_readonly)
        .copied()
        .collect();
    let header = message.header;
    let signers = usize::from(header.num_required_signatures);
    let is_signer = |i: usize| i < signers;
    let is_writable = |i: usize| {
        if i < signers {
            i < signers.saturating_sub(usize::from(header.num_readonly_signed_accounts))
        } else if i < static_len {
            i < static_len.saturating_sub(usize::from(header.num_readonly_unsigned_accounts))
        } else {
            i < static_len + loaded_writable.len()
        }
    };

    let phoenix_program = *phoenix_rise::ix::PHOENIX_PROGRAM_ID;
    let compute_budget_program = solana_compute_budget_interface::id();
    let token_program = phoenix_rise::ix::prelude::SPL_TOKEN_PROGRAM_ID;
    let ata_program = phoenix_rise::ix::prelude::ASSOCIATED_TOKEN_PROGRAM_ID;
    let trader_wallet = phoenix_rise::ix::prelude::get_trader_wallet_address(&expected.trader_pda)
        .map_err(|e| reject(format!("trader wallet derivation failed: {e}")))?;
    let (wrapper, direction) = expected_swap_wrapper(expected.input, expected.output)?;
    let mints: Vec<Pubkey> = [expected.input, expected.output]
        .into_iter()
        .filter_map(|kind| match kind {
            CollateralKind::Spl { mint } => Some(mint),
            _ => None,
        })
        .collect();

    let mut cu_limit: Option<u32> = None;
    let mut cu_price: Option<u64> = None;
    let mut reallocs = 0usize;
    let mut swaps = 0usize;
    // Temp accounts this transaction creates, which cleanup may close.
    let mut temps: Vec<(Pubkey, Pubkey)> = Vec::new();

    for (n, ix) in message.instructions.iter().enumerate() {
        let program = *keys
            .get(usize::from(ix.program_id_index))
            .ok_or_else(|| reject(format!("instruction {n} program index out of range")))?;
        let mut accounts = Vec::with_capacity(ix.accounts.len());
        for &index in &ix.accounts {
            let i = usize::from(index);
            let key = *keys
                .get(i)
                .ok_or_else(|| reject(format!("instruction {n} account index out of range")))?;
            accounts.push((key, is_signer(i), is_writable(i)));
        }
        let account = |pos: usize| accounts.get(pos).map(|(key, _, _)| *key);
        let data = ix.data.as_slice();

        if program == compute_budget_program {
            if !accounts.is_empty() {
                return Err(reject(format!(
                    "instruction {n}: compute budget instruction takes no accounts"
                )));
            }
            match data {
                [2, rest @ ..] if rest.len() == 4 && cu_limit.is_none() => {
                    let limit = u32::from_le_bytes(rest.try_into().expect("4 bytes"));
                    if limit > MAX_TRANSACTION_COMPUTE_UNITS {
                        return Err(reject(format!(
                            "compute unit limit {limit} exceeds {MAX_TRANSACTION_COMPUTE_UNITS}"
                        )));
                    }
                    cu_limit = Some(limit);
                }
                [3, rest @ ..] if rest.len() == 8 && cu_price.is_none() => {
                    cu_price = Some(u64::from_le_bytes(rest.try_into().expect("8 bytes")));
                }
                _ => {
                    return Err(reject(format!(
                        "instruction {n}: only one SetComputeUnitLimit and one SetComputeUnitPrice are allowed"
                    )))
                }
            }
            continue;
        }

        if program == phoenix_program {
            let disc: [u8; 8] = data
                .get(..8)
                .and_then(|d| d.try_into().ok())
                .ok_or_else(|| reject(format!("instruction {n}: short Phoenix instruction")))?;
            match P::from_discriminant(disc) {
                Some(P::ReallocTrader) => {
                    reallocs += 1;
                    if reallocs > 1
                        || data.len() != 8
                        || account(3) != Some(expected.authority)
                        || account(5) != Some(expected.trader_pda)
                    {
                        return Err(reject(format!(
                            "instruction {n}: ReallocTrader must be a single realloc of the trader account paid by the authority"
                        )));
                    }
                }
                Some(kind) if kind == wrapper => {
                    swaps += 1;
                    if swaps > 1 {
                        return Err(reject("more than one Phoenix swap instruction".to_string()));
                    }
                    let mut offset = 8;
                    if let Some(direction) = direction {
                        if data.get(8) != Some(&direction) {
                            return Err(reject(format!(
                                "instruction {n}: swap direction does not match {} -> {}",
                                kind_label(expected.input),
                                kind_label(expected.output)
                            )));
                        }
                        offset += 1;
                    }
                    let (Some(amount_in), Some(min_out)) =
                        (read_u64(data, offset), read_u64(data, offset + 8))
                    else {
                        return Err(reject(format!("instruction {n}: short swap payload")));
                    };
                    if amount_in == 0 || amount_in > expected.amount_in_atoms {
                        return Err(reject(format!(
                            "swap instruction debits {amount_in} atoms; the preflighted quote allows {}",
                            expected.amount_in_atoms
                        )));
                    }
                    if min_out < expected.min_amount_out_atoms {
                        return Err(reject(format!(
                            "swap instruction minimum output {min_out} is below the preflighted {}",
                            expected.min_amount_out_atoms
                        )));
                    }
                    let (signer_slot, trader_slot, mint_slots): (usize, usize, Vec<(usize, Pubkey)>) =
                        match kind {
                            phoenix_rise::ix::PhoenixInstruction::SwapNative => (8, 10, vec![]),
                            phoenix_rise::ix::PhoenixInstruction::SwapSpotWithUsdc => {
                                (8, 11, vec![(4, mints[0])])
                            }
                            phoenix_rise::ix::PhoenixInstruction::SwapSpotWithSol => {
                                (9, 11, vec![(4, mints[0])])
                            }
                            phoenix_rise::ix::PhoenixInstruction::SwapSpotWithSpot => {
                                (8, 9, vec![(4, mints[0]), (5, mints[1])])
                            }
                            _ => unreachable!(),
                        };
                    match accounts.get(signer_slot) {
                        Some((k, true, _)) if *k == expected.authority => {}
                        _ => {
                            return Err(reject(format!(
                                "instruction {n}: swap signer slot {signer_slot} is not authority {}",
                                expected.authority
                            )));
                        }
                    }
                    match accounts.get(trader_slot) {
                        Some((k, _, true)) if *k == expected.trader_pda => {}
                        _ => {
                            return Err(reject(format!(
                                "instruction {n}: swap trader slot {trader_slot} is not writable trader account {}",
                                expected.trader_pda
                            )));
                        }
                    }
                    for (slot, expected_mint) in mint_slots {
                        match accounts.get(slot) {
                            Some((k, _, _)) if *k == expected_mint => {}
                            _ => {
                                return Err(reject(format!(
                                    "instruction {n}: swap mint slot {slot} is not expected mint {expected_mint}"
                                )));
                            }
                        }
                    }
                }
                other => {
                    return Err(reject(format!(
                        "instruction {n}: Phoenix instruction {other:?} is not allowed in a {} -> {} swap",
                        kind_label(expected.input),
                        kind_label(expected.output)
                    )))
                }
            }
            continue;
        }

        if program == PARROT_PROGRAM_ID {
            if data == PARROT_CREATE_TEMP_ACCOUNT {
                let (Some(payer), Some(temp), Some(mint)) = (account(0), account(1), account(2))
                else {
                    return Err(reject(format!("instruction {n}: short CreateTempAccount")));
                };
                if payer != expected.authority || temp != parrot_temp_account(&payer, &mint) {
                    return Err(reject(format!(
                        "instruction {n}: CreateTempAccount must create the authority's own temp account"
                    )));
                }
                temps.push((temp, mint));
                continue;
            }
            if data == PARROT_SWEEP_TOKEN_ACCOUNT {
                let (Some(authority), Some(src), Some(dst), Some(recipient)) =
                    (account(0), account(1), account(2), account(3))
                else {
                    return Err(reject(format!("instruction {n}: short SweepTokenAccount")));
                };
                let mint = temps.iter().find(|(temp, _)| *temp == src).map(|(_, m)| *m);
                let own_ata = mint.and_then(|mint| {
                    phoenix_rise::ix::prelude::get_associated_token_address(
                        &expected.authority,
                        &mint,
                    )
                    .ok()
                });
                if authority != expected.authority
                    || recipient != expected.authority
                    || own_ata != Some(dst)
                {
                    return Err(reject(format!(
                        "instruction {n}: SweepTokenAccount must sweep a temp account into the authority's own ATA"
                    )));
                }
                continue;
            }
            return Err(reject(format!(
                "instruction {n}: Parrot instruction is not allowed"
            )));
        }

        if program == token_program {
            if data == [SPL_TOKEN_CLOSE_ACCOUNT]
                && account(0).is_some_and(|a| temps.iter().any(|(temp, _)| *temp == a))
                && account(1) == Some(expected.authority)
                && account(2) == Some(expected.authority)
                && accounts.len() == 3
            {
                continue;
            }
            return Err(reject(format!(
                "instruction {n}: only closing this transaction's temp accounts back to the authority is allowed"
            )));
        }

        if program == ata_program {
            if data == [ATA_CREATE_IDEMPOTENT] {
                if let (Some(payer), Some(ata), Some(owner), Some(mint)) =
                    (account(0), account(1), account(2), account(3))
                {
                    let derived =
                        phoenix_rise::ix::prelude::get_associated_token_address(&owner, &mint).ok();
                    if payer == expected.authority
                        && (owner == expected.authority || owner == trader_wallet)
                        && derived == Some(ata)
                    {
                        continue;
                    }
                }
            }
            return Err(reject(format!(
                "instruction {n}: only idempotent ATA creation for the authority or trader wallet is allowed"
            )));
        }

        return Err(reject(format!(
            "instruction {n}: program {program} is not allowed in a collateral swap"
        )));
    }

    if swaps != 1 {
        return Err(reject(
            "transaction does not contain the Phoenix swap instruction".to_string(),
        ));
    }
    let price = cu_price.unwrap_or(0);
    let limit = u128::from(cu_limit.unwrap_or(MAX_TRANSACTION_COMPUTE_UNITS));
    let priority_fee = (u128::from(price) * limit).div_ceil(1_000_000);
    let requested_fee = (u128::from(expected.compute_unit_price_micro_lamports.unwrap_or(0))
        * limit)
        .div_ceil(1_000_000);
    let ceiling = requested_fee.max(u128::from(MAX_SWAP_PRIORITY_FEE_LAMPORTS));
    if priority_fee > ceiling {
        return Err(reject(format!(
            "priority fee {priority_fee} lamports exceeds the {ceiling} lamport ceiling"
        )));
    }
    Ok(())
}

fn kind_label(kind: CollateralKind) -> String {
    match kind {
        CollateralKind::Usdc => "USDC".to_string(),
        CollateralKind::NativeSol => "SOL".to_string(),
        CollateralKind::Spl { mint } => mint.to_string(),
    }
}

// ── Isolated sweep planning ─────────────────────────────────────────────

/// What a child → parent sweep will move, and anything that would make it
/// a silent no-op on-chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChildSweepPlan {
    /// Spot asset indexes with a positive accounted balance in the child.
    pub spot_asset_indexes: Vec<u32>,
    /// Negative settled quote (collateral + unsettled funding), as positive
    /// lots; 0 when the child's quote balance is non-negative.
    pub quote_debt_lots: u64,
    pub parent_quote_lots: u64,
    pub cover_debt: bool,
    pub blocker: Option<String>,
}

/// Plan a child sweep from the SDK trader snapshot.
pub fn plan_child_sweep(trader: &Trader, child: u8, cover_debt: bool) -> ChildSweepPlan {
    let Some(sub) = trader.subaccount(child) else {
        return ChildSweepPlan {
            spot_asset_indexes: Vec::new(),
            quote_debt_lots: 0,
            parent_quote_lots: 0,
            cover_debt,
            blocker: Some(format!("subaccount {child} not found")),
        };
    };
    let mut spot_asset_indexes: Vec<u32> = sub
        .spot_collaterals
        .values()
        .filter(|s| s.balance > 0)
        .map(|s| s.asset_index)
        .collect();
    spot_asset_indexes.sort_unstable();
    let settled: i128 = sub
        .positions
        .values()
        .map(|p| i128::from(p.unsettled_funding_quote_lots))
        .sum::<i128>()
        + i128::from(sub.collateral.as_inner());
    let quote_debt_lots = if settled < 0 {
        u64::try_from(settled.unsigned_abs()).unwrap_or(u64::MAX)
    } else {
        0
    };
    let parent_quote_lots = trader
        .primary_subaccount()
        .map_or(0, |s| s.collateral.as_inner().max(0) as u64);
    let blocker = if quote_debt_lots > 0 && !spot_asset_indexes.is_empty() {
        if !cover_debt {
            Some(format!(
                "subaccount {child} has a negative quote balance ({} USDC); spot collateral would not sweep. Allow parent debt cover (omit --no-cover-debt) or deposit USDC first",
                atoms_to_ui_string(quote_debt_lots, USDC_DECIMALS)
            ))
        } else if parent_quote_lots < quote_debt_lots {
            Some(format!(
                "cross-margin holds {} USDC, not enough to cover subaccount {child}'s {} USDC quote debt before sweeping spot collateral",
                atoms_to_ui_string(parent_quote_lots, USDC_DECIMALS),
                atoms_to_ui_string(quote_debt_lots, USDC_DECIMALS)
            ))
        } else {
            None
        }
    } else {
        None
    };
    ChildSweepPlan {
        spot_asset_indexes,
        quote_debt_lots,
        parent_quote_lots,
        cover_debt,
        blocker,
    }
}

/// Options for sweeping an isolated child back to cross margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildSweepOptions {
    /// Cover a negative child quote balance from the parent first, so spot
    /// sweeps do not silently no-op.
    pub cover_debt: bool,
    /// Skip `ReallocTrader` on the parent (maintenance-mode sweeps, where
    /// realloc needs an active exchange).
    pub skip_realloc_trader: bool,
}

impl Default for ChildSweepOptions {
    fn default() -> Self {
        Self {
            cover_debt: true,
            skip_realloc_trader: false,
        }
    }
}

impl ChildSweepOptions {
    pub fn sdk(&self) -> SpotSweepOptions {
        SpotSweepOptions {
            parent_capacity_prepared: self.skip_realloc_trader,
            cover_quote_debt_from_parent: self.cover_debt,
        }
    }
}

/// Instructions that return all of a child's USDC and spot collateral to
/// the parent, without closing positions (callers close with their own
/// slippage-bounded orders first). Open orders in the child are cancelled.
pub fn child_sweep_ixs(
    builder: &PhoenixTxBuilder<'_>,
    trader: &Trader,
    child: u8,
    options: ChildSweepOptions,
) -> Result<Vec<solana_sdk::instruction::Instruction>, VulcanError> {
    builder
        .build_close_and_sweep_isolated_subaccount_with_options(trader, child, false, options.sdk())
        .map_err(|e| VulcanError::api("BUILD_SWEEP_FAILED", e.to_string()))
}

// ── Hawkeye ─────────────────────────────────────────────────────────────

/// Liquidation price from a Hawkeye `view_liquidation_price` return, as an
/// exact decimal string; `None` when Hawkeye reports no liquidation price
/// (zero ticks).
pub fn hawkeye_liquidation_price(
    ret: &phoenix_rise::ix::prelude::ViewLiquidationPriceReturn,
    calc: &phoenix_rise::math::MarketCalculator,
) -> Option<String> {
    (ret.liquidation_price_ticks > 0).then(|| {
        calc.ticks_to_decimal(phoenix_rise::math::Ticks::new(ret.liquidation_price_ticks))
            .normalize()
            .to_string()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::commands::trader_state::tests::metadata;
    use phoenix_rise::api::{SpotCollateral, TraderKey};
    use phoenix_rise::ix::PhoenixInstruction;
    use phoenix_rise::types::prelude::{CollateralAssetsResponse, SpotOraclePriceView};

    pub(crate) const SPL_INDEX: u32 = 0xFFFE_0002;

    /// A zero tick price is Hawkeye's "no liquidation price"; reporting it as
    /// 0 USD would read as "liquidated at any price".
    #[test]
    fn hawkeye_ticks_convert_to_usd_and_zero_means_none() {
        use phoenix_rise::ix::prelude::ViewLiquidationPriceReturn;
        use phoenix_rise::math::{MarketCalculator, QuoteLotsPerBaseLotPerTick};
        let calc = MarketCalculator::new(3, QuoteLotsPerBaseLotPerTick::new(1));
        let ret = ViewLiquidationPriceReturn {
            liquidation_price_ticks: 142_500,
            ..Default::default()
        };
        assert_eq!(
            hawkeye_liquidation_price(&ret, &calc).as_deref(),
            Some("142.5")
        );
        let none = ViewLiquidationPriceReturn::default();
        assert_eq!(hawkeye_liquidation_price(&none, &calc), None);
    }

    /// A swap's priority fee must reach the transaction as a SetComputeUnitPrice;
    /// zero must not add one.
    #[test]
    fn priority_fee_adds_compute_unit_price() {
        let ixs = crate::commands::trade::compute_budget_ixs(400_000, Some(5_000));
        assert_eq!(ixs.len(), 2);
        assert_eq!(
            crate::commands::trade::compute_budget_ixs(400_000, Some(0)).len(),
            1
        );
        assert_eq!(
            crate::commands::trade::compute_budget_ixs(400_000, None).len(),
            1
        );
    }

    pub(crate) fn spot_config(mint: Option<Pubkey>) -> SpotAssetConfig {
        SpotAssetConfig {
            mint: mint.map(|m| m.to_string()),
            is_active: true,
            perp_asset_index: None,
            perp_market_symbol: None,
            max_per_trader_balance: 1_000_000_000u64.into(),
            max_global_balance: 10_000_000_000u64.into(),
            curr_global_balance: 9_500_000_000u64.into(),
            min_margin_discount_bps: 500,
            max_margin_discount_bps: 1_000,
            max_liquidation_discount_bps: 0,
            min_liquidation_slippage_bps: 0,
            max_liquidation_size: 0u64.into(),
            oracle_price: Some(SpotOraclePriceView {
                ticks: 1u64.into(),
                tick_size: 1u64.into(),
                base_lot_decimals: 0,
                last_update_slot: None,
                last_update_timestamp: None,
                stale_threshold_slots: None,
                hard_stale_multiplier: None,
            }),
        }
    }

    pub(crate) fn registry(mint: Pubkey) -> Vec<CollateralAssetMetadata> {
        vec![
            CollateralAssetMetadata {
                asset_index: i64::from(NATIVE_SOL_ASSET_INDEX),
                symbol: "SOL".to_string(),
                decimals: 9,
                spot: Some(spot_config(None)),
                metadata: None,
            },
            CollateralAssetMetadata {
                asset_index: i64::from(SPL_INDEX),
                symbol: "cbBTC".to_string(),
                decimals: 8,
                spot: Some(spot_config(Some(mint))),
                metadata: None,
            },
        ]
    }

    pub(crate) fn metadata_with_spl(mint: Pubkey) -> PhoenixMetadata {
        let mut md = metadata(false);
        md.apply_spot_collaterals(CollateralAssetsResponse {
            slot: None,
            assets: registry(mint),
        })
        .expect("registry applies");
        md
    }

    fn kinds(ixs: &[solana_sdk::instruction::Instruction]) -> Vec<Option<PhoenixInstruction>> {
        use PhoenixInstruction::*;
        ixs.iter()
            .map(|ix| {
                [
                    ReallocTrader,
                    SyncSpot,
                    SyncNative,
                    WithdrawSpot,
                    WithdrawNativeSol,
                    TransferNativeSol,
                    TransferSpot,
                    TransferNativeSolFromChildToParent,
                    TransferSpotFromChildToParent,
                    TransferCollateralChildToParent,
                    TransferCollateral,
                    WithdrawFunds,
                ]
                .into_iter()
                .find(|k| ix.data.starts_with(&k.discriminant()))
            })
            .collect()
    }

    #[test]
    fn asset_rows_report_caps_headroom_and_pricing() {
        let rows = collateral_asset_rows(&registry(Pubkey::new_unique()));
        assert_eq!(rows[0].symbol, "USDC");
        let btc = rows.iter().find(|r| r.symbol == "cbBTC").unwrap();
        assert_eq!(btc.kind, "spl");
        assert_eq!(btc.pricing, "oracle");
        // 10_000_000_000 cap - 9_500_000_000 used at 8 decimals.
        assert_eq!(btc.global_remaining.as_deref(), Some("5"));
        // Per-trader cap (10 cbBTC) is looser than the 5 cbBTC global room.
        assert_eq!(btc.new_trader_headroom.as_deref(), Some("5"));
        // 95% of the cap used: discount 500 + 500 * 0.95 = 975 bps.
        assert_eq!(btc.current_ltv_bps, 9_025);
        let sol = rows.iter().find(|r| r.symbol == "SOL").unwrap();
        assert_eq!(sol.kind, "native");
        assert_eq!(sol.asset_index.as_deref(), Some("0xffff0000"));
    }

    #[test]
    fn resolves_usdc_sol_and_spl_case_insensitively() {
        let mint = Pubkey::new_unique();
        let assets = registry(mint);
        assert!(resolve_collateral_asset("usdc", &assets).unwrap().is_usdc());
        let sol = resolve_collateral_asset("sol", &assets).unwrap();
        assert_eq!(sol.kind, CollateralKind::NativeSol);
        assert_eq!(sol.asset_index, Some(NATIVE_SOL_ASSET_INDEX));
        let btc = resolve_collateral_asset("CBBTC", &assets).unwrap();
        assert_eq!(btc.kind, CollateralKind::Spl { mint });
        assert_eq!(btc.decimals, 8);
        let err = resolve_collateral_asset("DOGE", &assets).unwrap_err();
        assert_eq!(err.code, "UNKNOWN_COLLATERAL_ASSET");
    }

    /// A registry row with no mint but a non-SOL index would otherwise be
    /// moved with native SOL instructions.
    #[test]
    fn mintless_non_sol_asset_is_rejected() {
        let mut assets = registry(Pubkey::new_unique());
        assets[0].asset_index = 7;
        assert!(resolve_collateral_asset("SOL", &assets).is_err());
    }

    /// `0.1 * 1e9` in f64 is 100000000.00000001; naive multiply-and-floor
    /// conversions are off by one atom on many inputs.
    #[test]
    fn ui_amounts_convert_exactly() {
        assert_eq!(ui_amount_to_atoms(0.1, 9).unwrap(), 100_000_000);
        assert_eq!(ui_amount_to_atoms(1.23456789, 9).unwrap(), 1_234_567_890);
        assert_eq!(ui_amount_to_atoms(0.3, 6).unwrap(), 300_000);
        assert_eq!(ui_amount_to_atoms(1234.567891, 6).unwrap(), 1_234_567_891);
        assert_eq!(ui_amount_to_atoms(0.00000001, 8).unwrap(), 1);
        assert_eq!(ui_amount_to_atoms(21.5, 8).unwrap(), 2_150_000_000);
        assert_eq!(
            decimal_str_to_atoms("1.500000000000", 6).unwrap(),
            1_500_000
        );
    }

    #[test]
    fn ui_amounts_reject_invalid_inputs() {
        for bad in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
            assert_eq!(
                ui_amount_to_atoms(bad, 9).unwrap_err().code,
                "INVALID_AMOUNT"
            );
        }
        assert_eq!(
            ui_amount_to_atoms(0.0000001, 6).unwrap_err().code,
            "AMOUNT_PRECISION_EXCEEDED"
        );
        assert_eq!(
            ui_amount_to_atoms(1e30, 9).unwrap_err().code,
            "AMOUNT_OVERFLOW"
        );
        assert!(decimal_str_to_atoms("1e5", 6).is_err());
        assert_eq!(atoms_to_ui_string(100_000_000, 9), "0.1");
        assert_eq!(atoms_to_ui_string(2_000_000_000, 9), "2");
    }

    #[test]
    fn headroom_is_the_tighter_of_trader_and_global_caps() {
        let caps = SpotCollateralCaps {
            max_per_trader_balance: 1_000,
            max_global_balance: 10_000,
            curr_global_balance: 9_700,
        };
        let ok = check_deposit_headroom(caps, 0, None, 0, 300);
        assert_eq!(ok.headroom_atoms, 300);
        assert!(!ok.exceeds_cap);
        let over = check_deposit_headroom(caps, 900, None, 0, 200);
        assert_eq!(over.headroom_atoms, 100);
        assert!(over.exceeds_cap);
        let sol = CollateralAsset {
            symbol: "SOL".into(),
            asset_index: Some(NATIVE_SOL_ASSET_INDEX),
            decimals: 9,
            kind: CollateralKind::NativeSol,
            spot: None,
        };
        assert_eq!(
            require_headroom(&over, &sol).unwrap_err().code,
            "SPOT_COLLATERAL_CAP_EXCEEDED"
        );
        // A raised trader-specific cap wins over the default.
        assert_eq!(
            check_deposit_headroom(caps, 900, Some(5_000), 0, 200).headroom_atoms,
            300
        );
    }

    #[test]
    fn spot_isolated_funding_moves_exact_atoms() {
        use phoenix_rise::ix::prelude::IsolatedCollateralFlow;
        let sol = sol_asset();
        match spot_isolated_collateral_flow(&sol, 0.3).unwrap() {
            IsolatedCollateralFlow::TransferSpotFromCrossMargin { token, amount } => {
                assert_eq!(token, SpotCollateralToken::NativeSol);
                assert_eq!(amount, 300_000_000);
            }
            other => panic!("unexpected flow {other:?}"),
        }
        assert!(spot_isolated_collateral_flow(&CollateralAsset::usdc(), 1.0).is_err());

        // The SDK isolated order funds the child with the spot transfer.
        let md = metadata_with_spl(Pubkey::new_unique());
        let builder = PhoenixTxBuilder::new(&md);
        let trader = trader_with_child(0, 0);
        let ixs = builder
            .build_isolated_market_order(
                &trader,
                "SOL",
                phoenix_rise::ix::types::Side::Bid,
                10,
                Some(spot_isolated_collateral_flow(&sol, 0.3).unwrap()),
                false,
                None,
            )
            .unwrap();
        let transfer = ixs
            .iter()
            .find(|ix| {
                ix.data
                    .starts_with(&PhoenixInstruction::TransferNativeSol.discriminant())
            })
            .expect("native SOL transfer into the child");
        assert_eq!(transfer.data[8..16], 300_000_000u64.to_le_bytes());
    }

    #[test]
    fn native_sol_deposit_keeps_a_fee_reserve() {
        assert!(check_native_sol_wallet_balance(1_020_000_000, 1_000_000_000, 10_000_000).is_ok());
        assert_eq!(
            check_native_sol_wallet_balance(1_005_000_000, 1_000_000_000, 10_000_000)
                .unwrap_err()
                .code,
            "INSUFFICIENT_WALLET_BALANCE"
        );
    }

    #[test]
    fn deposit_withdraw_sweep_and_transfer_build_expected_instructions() {
        use PhoenixInstruction::*;
        let mint = Pubkey::new_unique();
        let md = metadata_with_spl(mint);
        let builder = PhoenixTxBuilder::new(&md);
        let (authority, pda, dst) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );

        let ixs = builder
            .build_deposit_native_sol(authority, pda, 100_000_000)
            .unwrap();
        assert_eq!(kinds(&ixs).last().copied().flatten(), Some(SyncNative));

        let ixs = builder
            .build_deposit_spot(authority, pda, mint, None, 150)
            .unwrap();
        assert_eq!(kinds(&ixs).last().copied().flatten(), Some(SyncSpot));

        let ixs = builder
            .build_withdraw_native_sol(authority, pda, None, spot_withdraw_action(5))
            .unwrap();
        assert_eq!(kinds(&ixs), vec![Some(WithdrawNativeSol)]);
        // WithoutExcess is tag 2 followed by the amount.
        assert_eq!(ixs[0].data[8], 2);
        assert_eq!(ixs[0].data[9..17], 5u64.to_le_bytes());

        let ixs = builder
            .build_withdraw_spot(authority, pda, mint, None, spot_withdraw_action(7), false)
            .unwrap();
        assert_eq!(kinds(&ixs), vec![None, Some(WithdrawSpot)]);

        let ixs = builder
            .build_sweep_excess_collateral(authority, pda, SpotCollateralToken::NativeSol)
            .unwrap();
        assert_eq!(
            kinds(&ixs),
            vec![
                Some(ReallocTrader),
                Some(SyncNative),
                Some(WithdrawNativeSol)
            ]
        );

        let ixs = builder
            .build_transfer_spot_collateral(
                authority,
                pda,
                dst,
                SpotCollateralToken::Spl { mint },
                42,
            )
            .unwrap();
        assert_eq!(
            kinds(&ixs),
            vec![Some(ReallocTrader), None, Some(TransferSpot)]
        );
    }

    fn trader_with_child(child_collateral: i64, parent_collateral: i64) -> Trader {
        let mut trader = Trader::new(TraderKey::new(Pubkey::new_unique()));
        let parent = SubaccountState {
            subaccount_index: 0,
            collateral: SignedQuoteLots::new(parent_collateral),
            ..Default::default()
        };
        let mut child = SubaccountState {
            subaccount_index: 1,
            collateral: SignedQuoteLots::new(child_collateral),
            ..Default::default()
        };
        for (asset_index, balance, decimals) in
            [(NATIVE_SOL_ASSET_INDEX, 700u64, 9u8), (SPL_INDEX, 300, 8)]
        {
            child.spot_collaterals.insert(
                asset_index,
                SpotCollateral {
                    asset_index,
                    symbol: String::new(),
                    balance,
                    decimals,
                    max_balance: None,
                },
            );
        }
        trader.subaccounts.insert(0, parent);
        trader.subaccounts.insert(1, child);
        trader
    }

    /// Closing an isolated child used to sweep only USDC, stranding SOL and
    /// SPL collateral; a negative child quote balance made the spot sweeps
    /// silent no-ops unless the parent covered the debt first.
    #[test]
    fn child_sweep_returns_spot_collateral_and_covers_quote_debt() {
        use PhoenixInstruction::*;
        let mint = Pubkey::new_unique();
        let md = metadata_with_spl(mint);
        let builder = PhoenixTxBuilder::new(&md);

        let trader = trader_with_child(-2_000_000, 5_000_000);
        let plan = plan_child_sweep(&trader, 1, true);
        assert_eq!(plan.quote_debt_lots, 2_000_000);
        assert_eq!(
            plan.spot_asset_indexes,
            vec![SPL_INDEX, NATIVE_SOL_ASSET_INDEX]
        );
        assert_eq!(plan.blocker, None);

        let ixs = child_sweep_ixs(&builder, &trader, 1, ChildSweepOptions::default()).unwrap();
        let k = kinds(&ixs);
        let pos = |kind| k.iter().position(|x| *x == Some(kind)).unwrap();
        assert!(pos(TransferCollateral) < pos(TransferSpotFromChildToParent));
        assert!(pos(TransferCollateral) < pos(TransferNativeSolFromChildToParent));
        assert_eq!(
            k.last().copied().flatten(),
            Some(TransferCollateralChildToParent)
        );

        // Opting out of the cover leaves spot stranded, so it is a blocker.
        assert!(plan_child_sweep(&trader, 1, false).blocker.is_some());
        // A parent that cannot cover the debt is a blocker too.
        let poor = trader_with_child(-2_000_000, 1_000_000);
        assert!(plan_child_sweep(&poor, 1, true).blocker.is_some());

        // Maintenance-mode sweeps skip the parent realloc.
        let healthy = trader_with_child(1_000_000, 0);
        let ixs = child_sweep_ixs(
            &builder,
            &healthy,
            1,
            ChildSweepOptions {
                cover_debt: true,
                skip_realloc_trader: true,
            },
        )
        .unwrap();
        assert!(!kinds(&ixs).contains(&Some(ReallocTrader)));
    }

    fn signed_v0_tx(
        payer: &solana_sdk::signature::Keypair,
    ) -> solana_sdk::transaction::VersionedTransaction {
        use solana_sdk::message::{v0, VersionedMessage};
        use solana_sdk::signer::Signer;
        let ix = solana_sdk::instruction::Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![solana_sdk::instruction::AccountMeta::new(
                payer.pubkey(),
                true,
            )],
        );
        let msg = v0::Message::try_compile(
            &payer.pubkey(),
            &[ix],
            &[],
            solana_sdk::hash::Hash::new_unique(),
        )
        .unwrap();
        solana_sdk::transaction::VersionedTransaction {
            signatures: vec![solana_sdk::signature::Signature::default()],
            message: VersionedMessage::V0(msg),
        }
    }

    #[test]
    fn prebuilt_v0_transactions_decode_validate_and_sign() {
        use base64::Engine as _;
        use solana_sdk::signer::Signer;
        let payer = solana_sdk::signature::Keypair::new();
        let tx = signed_v0_tx(&payer);
        let b64 =
            base64::engine::general_purpose::STANDARD.encode(bincode::serialize(&tx).unwrap());
        let decoded = decode_versioned_transaction(&b64).unwrap();
        validate_prebuilt_transaction(&decoded, &payer.pubkey()).unwrap();

        // Signing the message verbatim yields a verifying transaction.
        let signed = solana_sdk::transaction::VersionedTransaction::try_new(
            decoded.message.clone(),
            &[&payer],
        )
        .unwrap();
        assert!(signed.verify_with_results().iter().all(|ok| *ok));

        let other = Pubkey::new_unique();
        assert_eq!(
            validate_prebuilt_transaction(&decoded, &other)
                .unwrap_err()
                .code,
            "SWAP_TX_INVALID"
        );
        assert!(decode_versioned_transaction("not base64!").is_err());

        let legacy = solana_sdk::transaction::VersionedTransaction::from(
            solana_sdk::transaction::Transaction::new_with_payer(&[], Some(&payer.pubkey())),
        );
        assert!(validate_prebuilt_transaction(&legacy, &payer.pubkey()).is_err());
    }

    /// A USDC -> SPL swap shaped like the production swap builder's output:
    /// compute budget, temp-account and ATA staging, realloc, the Phoenix
    /// wrapper, then the temp closes.
    struct SwapFixture {
        payer: solana_sdk::signature::Keypair,
        trader_pda: Pubkey,
        mint: Pubkey,
        quote_mint: Pubkey,
    }

    const FIXTURE_IN: u64 = 5_000_000;
    const FIXTURE_MIN_OUT: u64 = 100;

    impl SwapFixture {
        fn new() -> Self {
            Self {
                payer: solana_sdk::signature::Keypair::new(),
                trader_pda: Pubkey::new_unique(),
                mint: Pubkey::new_unique(),
                quote_mint: Pubkey::new_unique(),
            }
        }

        fn authority(&self) -> Pubkey {
            use solana_sdk::signer::Signer;
            self.payer.pubkey()
        }

        fn expected(&self) -> ExpectedSwap {
            ExpectedSwap {
                authority: self.authority(),
                trader_pda: self.trader_pda,
                input: CollateralKind::Usdc,
                output: CollateralKind::Spl { mint: self.mint },
                amount_in_atoms: FIXTURE_IN,
                min_amount_out_atoms: FIXTURE_MIN_OUT,
                compute_unit_price_micro_lamports: None,
            }
        }

        fn swap_ix(
            &self,
            trader_pda: Pubkey,
            direction: u8,
            amount_in: u64,
            min_out: u64,
        ) -> solana_sdk::instruction::Instruction {
            self.swap_ix_with_mint(self.mint, trader_pda, direction, amount_in, min_out)
        }

        fn swap_ix_with_mint(
            &self,
            spot_mint: Pubkey,
            trader_pda: Pubkey,
            direction: u8,
            amount_in: u64,
            min_out: u64,
        ) -> solana_sdk::instruction::Instruction {
            use solana_sdk::instruction::{AccountMeta, Instruction};
            let mut data = phoenix_rise::ix::PhoenixInstruction::SwapSpotWithUsdc
                .discriminant()
                .to_vec();
            data.push(direction);
            data.extend_from_slice(&amount_in.to_le_bytes());
            data.extend_from_slice(&min_out.to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes());
            let authority = self.authority();
            let wallet = phoenix_rise::ix::prelude::get_trader_wallet_address(&trader_pda).unwrap();
            let wallet_ata =
                phoenix_rise::ix::prelude::get_associated_token_address(&wallet, &spot_mint)
                    .unwrap();
            // Canonical SwapSpotWithUsdc account layout:
            // 0: phoenix_program, 1: log_authority, 2: global_config, 3: perp_asset_map,
            // 4: spot_mint, 5: global_vault, 6: token_program, 7: trader_phoenix_wallet,
            // 8: signer, 9: signer_quote_ata, 10: signer_spot_ata, 11: trader_account,
            // 12: withdraw_queue, 13: spot_trader_phoenix_wallet_ata
            Instruction {
                program_id: *phoenix_rise::ix::PHOENIX_PROGRAM_ID,
                accounts: vec![
                    AccountMeta::new_readonly(*phoenix_rise::ix::PHOENIX_PROGRAM_ID, false),
                    AccountMeta::new_readonly(Pubkey::new_unique(), false),
                    AccountMeta::new(Pubkey::new_unique(), false),
                    AccountMeta::new_readonly(Pubkey::new_unique(), false),
                    AccountMeta::new_readonly(spot_mint, false),
                    AccountMeta::new(Pubkey::new_unique(), false),
                    AccountMeta::new_readonly(
                        phoenix_rise::ix::prelude::SPL_TOKEN_PROGRAM_ID,
                        false,
                    ),
                    AccountMeta::new_readonly(wallet, false),
                    AccountMeta::new(authority, true),
                    AccountMeta::new(parrot_temp_account(&authority, &self.quote_mint), false),
                    AccountMeta::new(parrot_temp_account(&authority, &spot_mint), false),
                    AccountMeta::new(trader_pda, false),
                    AccountMeta::new(Pubkey::new_unique(), false),
                    AccountMeta::new(wallet_ata, false),
                ],
                data,
            }
        }

        fn instructions(&self) -> Vec<solana_sdk::instruction::Instruction> {
            use solana_compute_budget_interface::ComputeBudgetInstruction;
            use solana_sdk::instruction::{AccountMeta, Instruction};
            let authority = self.authority();
            let create_temp = |mint: Pubkey| Instruction {
                program_id: PARROT_PROGRAM_ID,
                accounts: vec![
                    AccountMeta::new(authority, true),
                    AccountMeta::new(parrot_temp_account(&authority, &mint), false),
                    AccountMeta::new_readonly(mint, false),
                ],
                data: PARROT_CREATE_TEMP_ACCOUNT.to_vec(),
            };
            let close_temp = |mint: Pubkey| Instruction {
                program_id: phoenix_rise::ix::prelude::SPL_TOKEN_PROGRAM_ID,
                accounts: vec![
                    AccountMeta::new(parrot_temp_account(&authority, &mint), false),
                    AccountMeta::new(authority, false),
                    AccountMeta::new_readonly(authority, true),
                ],
                data: vec![SPL_TOKEN_CLOSE_ACCOUNT],
            };
            let wallet =
                phoenix_rise::ix::prelude::get_trader_wallet_address(&self.trader_pda).unwrap();
            let wallet_ata =
                phoenix_rise::ix::prelude::get_associated_token_address(&wallet, &self.mint)
                    .unwrap();
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(400_000),
                ComputeBudgetInstruction::set_compute_unit_price(1_000),
                create_temp(self.quote_mint),
                create_temp(self.mint),
                Instruction {
                    program_id: phoenix_rise::ix::prelude::ASSOCIATED_TOKEN_PROGRAM_ID,
                    accounts: vec![
                        AccountMeta::new(authority, true),
                        AccountMeta::new(wallet_ata, false),
                        AccountMeta::new_readonly(wallet, false),
                        AccountMeta::new_readonly(self.mint, false),
                    ],
                    data: vec![ATA_CREATE_IDEMPOTENT],
                },
                phoenix_rise::ix::prelude::create_realloc_trader_ix(
                    authority,
                    authority,
                    self.trader_pda,
                )
                .into(),
                self.swap_ix(self.trader_pda, 1, FIXTURE_IN, FIXTURE_MIN_OUT),
                close_temp(self.quote_mint),
                close_temp(self.mint),
            ]
        }

        fn lookup_table(&self) -> (Pubkey, Vec<Pubkey>) {
            (Pubkey::new_unique(), vec![self.mint, self.trader_pda])
        }

        fn tx(
            &self,
            ixs: &[solana_sdk::instruction::Instruction],
            tables: &[(Pubkey, Vec<Pubkey>)],
        ) -> solana_sdk::transaction::VersionedTransaction {
            use solana_sdk::message::{v0, AddressLookupTableAccount, VersionedMessage};
            let alts: Vec<AddressLookupTableAccount> = tables
                .iter()
                .map(|(key, addresses)| AddressLookupTableAccount {
                    key: *key,
                    addresses: addresses.clone(),
                })
                .collect();
            let msg = v0::Message::try_compile(
                &self.authority(),
                ixs,
                &alts,
                solana_sdk::hash::Hash::new_unique(),
            )
            .unwrap();
            solana_sdk::transaction::VersionedTransaction {
                signatures: vec![solana_sdk::signature::Signature::default()],
                message: VersionedMessage::V0(msg),
            }
        }

        fn check(
            &self,
            ixs: &[solana_sdk::instruction::Instruction],
            expected: &ExpectedSwap,
        ) -> Result<(), VulcanError> {
            validate_swap_v0_transaction(&self.tx(ixs, &[]), &[], expected)
        }
    }

    fn assert_swap_rejected(result: Result<(), VulcanError>, why: &str) {
        let err = result.expect_err(why);
        assert_eq!(err.code, "SWAP_TX_INVALID", "{why}: {}", err.message);
    }

    #[test]
    fn swap_validator_accepts_the_builder_shape_with_and_without_lookup_tables() {
        let f = SwapFixture::new();
        let ixs = f.instructions();
        f.check(&ixs, &f.expected()).unwrap();

        let table = f.lookup_table();
        let tx = f.tx(&ixs, std::slice::from_ref(&table));
        let solana_sdk::message::VersionedMessage::V0(msg) = &tx.message else {
            unreachable!()
        };
        // The trader account and mint really are loaded from the table.
        assert_eq!(msg.address_table_lookups.len(), 1);
        assert!(!msg.account_keys.contains(&f.trader_pda));
        validate_swap_v0_transaction(&tx, std::slice::from_ref(&table), &f.expected()).unwrap();

        // An unresolved or truncated table cannot be checked, so it is refused.
        assert_swap_rejected(
            validate_swap_v0_transaction(&tx, &[], &f.expected()),
            "unresolved lookup table",
        );
        assert_swap_rejected(
            validate_swap_v0_transaction(&tx, &[(table.0, vec![f.mint])], &f.expected()),
            "truncated lookup table",
        );
        // A table that swaps in another trader account is caught after
        // resolution.
        let forged = (table.0, vec![f.mint, Pubkey::new_unique()]);
        assert_swap_rejected(
            validate_swap_v0_transaction(&tx, &[forged], &f.expected()),
            "lookup table resolving to another trader account",
        );
    }

    #[test]
    fn swap_validator_rejects_tampered_transactions() {
        use solana_compute_budget_interface::ComputeBudgetInstruction;
        let f = SwapFixture::new();
        let expected = f.expected();
        let swap_at = 6;

        let mut ixs = f.instructions();
        let mut transfer = 2u32.to_le_bytes().to_vec();
        transfer.extend_from_slice(&1_000_000_000u64.to_le_bytes());
        ixs.push(solana_sdk::instruction::Instruction {
            program_id: phoenix_rise::ix::prelude::SYSTEM_PROGRAM_ID,
            accounts: vec![
                solana_sdk::instruction::AccountMeta::new(f.authority(), true),
                solana_sdk::instruction::AccountMeta::new(Pubkey::new_unique(), false),
            ],
            data: transfer,
        });
        assert_swap_rejected(f.check(&ixs, &expected), "system transfer");

        let mut ixs = f.instructions();
        ixs.push(f.swap_ix(f.trader_pda, 1, FIXTURE_IN, FIXTURE_MIN_OUT));
        assert_swap_rejected(f.check(&ixs, &expected), "second Phoenix swap");

        let mut ixs = f.instructions();
        ixs.remove(swap_at);
        assert_swap_rejected(f.check(&ixs, &expected), "missing swap");

        let mut ixs = f.instructions();
        ixs[swap_at] = f.swap_ix(Pubkey::new_unique(), 1, FIXTURE_IN, FIXTURE_MIN_OUT);
        assert_swap_rejected(f.check(&ixs, &expected), "swap for another trader");

        let mut other_trader = f.expected();
        other_trader.trader_pda = Pubkey::new_unique();
        assert_swap_rejected(
            f.check(&f.instructions(), &other_trader),
            "wrong trader_pda",
        );

        let mut ixs = f.instructions();
        ixs[swap_at] = f.swap_ix(f.trader_pda, 1, FIXTURE_IN, FIXTURE_MIN_OUT - 1);
        assert_swap_rejected(f.check(&ixs, &expected), "lower min_amount_out");

        let mut ixs = f.instructions();
        ixs[swap_at] = f.swap_ix(f.trader_pda, 1, FIXTURE_IN + 1, FIXTURE_MIN_OUT);
        assert_swap_rejected(f.check(&ixs, &expected), "higher amount_in");

        let mut ixs = f.instructions();
        ixs[swap_at] = f.swap_ix(f.trader_pda, 0, FIXTURE_IN, FIXTURE_MIN_OUT);
        assert_swap_rejected(f.check(&ixs, &expected), "reversed direction");

        // A wrapper for a different asset pair.
        let mut sol_out = f.expected();
        sol_out.output = CollateralKind::NativeSol;
        assert_swap_rejected(f.check(&f.instructions(), &sol_out), "wrong wrapper");

        // 400k CU at 5 SOL/CU-ish: far past the 0.001 SOL default ceiling.
        let mut ixs = f.instructions();
        ixs[1] = ComputeBudgetInstruction::set_compute_unit_price(10_000_000);
        assert_swap_rejected(f.check(&ixs, &expected), "excessive priority fee");
        // The same price is fine when the caller asked for it.
        let mut asked = f.expected();
        asked.compute_unit_price_micro_lamports = Some(10_000_000);
        f.check(&ixs, &asked).unwrap();

        let mut ixs = f.instructions();
        ixs.insert(1, ComputeBudgetInstruction::set_compute_unit_limit(200_000));
        assert_swap_rejected(f.check(&ixs, &expected), "duplicate compute limit");

        // Closing a temp account to someone else, or an account the
        // transaction did not create.
        let mut ixs = f.instructions();
        ixs.last_mut().unwrap().accounts[1].pubkey = Pubkey::new_unique();
        assert_swap_rejected(f.check(&ixs, &expected), "close to another wallet");
        let mut ixs = f.instructions();
        ixs.last_mut().unwrap().accounts[0].pubkey = Pubkey::new_unique();
        assert_swap_rejected(f.check(&ixs, &expected), "close of a foreign account");

        // ATA creation for an unrelated owner.
        let mut ixs = f.instructions();
        let stranger = Pubkey::new_unique();
        ixs[4].accounts[1].pubkey =
            phoenix_rise::ix::prelude::get_associated_token_address(&stranger, &f.mint).unwrap();
        ixs[4].accounts[2].pubkey = stranger;
        assert_swap_rejected(f.check(&ixs, &expected), "ATA for a stranger");
    }

    fn sol_asset() -> CollateralAsset {
        resolve_collateral_asset("SOL", &registry(Pubkey::new_unique())).unwrap()
    }

    #[test]
    fn swap_quote_must_respect_slippage_and_requested_input() {
        assert!(check_swap_quote(1_000, 1_000, 10_000, 9_950, 50).is_ok());
        assert_eq!(
            check_swap_quote(1_000, 1_000, 10_000, 9_900, 50)
                .unwrap_err()
                .code,
            "SWAP_SLIPPAGE_EXCEEDED"
        );
        assert_eq!(
            check_swap_quote(1_000, 1_001, 10_000, 10_000, 50)
                .unwrap_err()
                .code,
            "SWAP_TX_INVALID"
        );
        assert!(check_swap_quote(1_000, 1_000, 0, 0, 50).is_err());
    }

    #[test]
    fn swap_preflight_checks_balance_funding_and_caps() {
        let mint = Pubkey::new_unique();
        let md = metadata_with_spl(mint);
        let mut trader = Trader::new(TraderKey::new(Pubkey::new_unique()));
        trader.subaccounts.insert(
            0,
            SubaccountState {
                subaccount_index: 0,
                collateral: SignedQuoteLots::new(10_000_000),
                ..Default::default()
            },
        );
        let sub = trader.subaccount(0).unwrap().clone();
        let portfolio = trader.subaccount_portfolio(0, &md).unwrap();
        let usdc = CollateralAsset::usdc();
        let btc = resolve_collateral_asset("cbBTC", &registry(mint)).unwrap();

        // 5 USDC -> 100 cbBTC atoms with no positions: healthy to healthy.
        let ok = swap_preflight(&portfolio, &sub, &md, &usdc, &btc, 5_000_000, 100).unwrap();
        assert!(ok.allowed, "{:?}", ok.reason);
        assert_eq!(ok.credited_out_atoms, 100);

        // More USDC than the account holds.
        let short = swap_preflight(&portfolio, &sub, &md, &usdc, &btc, 50_000_000, 100).unwrap();
        assert!(!short.allowed);

        // Output beyond the global cap headroom lands partly uncounted.
        let over =
            swap_preflight(&portfolio, &sub, &md, &usdc, &btc, 5_000_000, 600_000_000).unwrap();
        assert!(!over.allowed);
        assert_eq!(over.credited_out_atoms, 500_000_000);

        // Same asset in and out.
        let same = swap_preflight(&portfolio, &sub, &md, &usdc, &usdc, 1, 1).unwrap();
        assert!(!same.allowed);
        let _ = sol_asset();
    }

    #[test]
    fn rejects_expected_mint_or_trader_only_in_remaining_accounts() {
        use solana_sdk::instruction::AccountMeta;
        let f = SwapFixture::new();
        let other_mint = Pubkey::new_unique();
        let other_trader = Pubkey::new_unique();

        // Case 1: wrong mint in canonical slot 4, expected mint smuggled only into remaining accounts.
        let mut wrong_mint_ix =
            f.swap_ix_with_mint(other_mint, f.trader_pda, 1, FIXTURE_IN, FIXTURE_MIN_OUT);
        wrong_mint_ix
            .accounts
            .push(AccountMeta::new_readonly(f.mint, false));
        let mut ixs = f.instructions();
        let swap_pos = ixs
            .iter()
            .position(|ix| {
                ix.program_id == *phoenix_rise::ix::PHOENIX_PROGRAM_ID
                    && ix.data.starts_with(
                        &phoenix_rise::ix::PhoenixInstruction::SwapSpotWithUsdc.discriminant(),
                    )
            })
            .unwrap();
        ixs[swap_pos] = wrong_mint_ix;
        let msg = solana_sdk::message::v0::Message::try_compile(
            &f.authority(),
            &ixs,
            &[],
            solana_sdk::hash::Hash::new_unique(),
        )
        .unwrap();
        let tx = solana_sdk::transaction::VersionedTransaction {
            signatures: vec![solana_sdk::signature::Signature::default()],
            message: solana_sdk::message::VersionedMessage::V0(msg),
        };
        let err = validate_swap_v0_transaction(&tx, &[], &f.expected()).unwrap_err();
        assert_eq!(err.code, "SWAP_TX_INVALID");

        // Case 2: wrong trader in canonical slot 11, expected trader smuggled only into remaining accounts.
        let mut wrong_trader_ix =
            f.swap_ix_with_mint(f.mint, other_trader, 1, FIXTURE_IN, FIXTURE_MIN_OUT);
        wrong_trader_ix
            .accounts
            .push(AccountMeta::new(f.trader_pda, false));
        let mut ixs2 = f.instructions();
        ixs2[swap_pos] = wrong_trader_ix;
        let msg2 = solana_sdk::message::v0::Message::try_compile(
            &f.authority(),
            &ixs2,
            &[],
            solana_sdk::hash::Hash::new_unique(),
        )
        .unwrap();
        let tx2 = solana_sdk::transaction::VersionedTransaction {
            signatures: vec![solana_sdk::signature::Signature::default()],
            message: solana_sdk::message::VersionedMessage::V0(msg2),
        };
        let err2 = validate_swap_v0_transaction(&tx2, &[], &f.expected()).unwrap_err();
        assert_eq!(err2.code, "SWAP_TX_INVALID");
    }
}
