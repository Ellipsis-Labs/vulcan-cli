//! Margin command execution.

use crate::cli::margin::MarginCommand;
use crate::commands::collateral::{
    atoms_to_ui_string, check_deposit_headroom, check_spot_withdrawable, child_sweep_ixs,
    plan_child_sweep, require_headroom, resolve_collateral_asset, spot_withdraw_action,
    subaccount_spot_balance, ui_amount_to_atoms, ChildSweepOptions, CollateralAsset,
    CollateralKind, USDC_DECIMALS,
};
use crate::commands::trader_state::{SpotCollateralBalance, TraderStateResponse};
use crate::context::AppContext;
use crate::error::VulcanError;
use crate::output::{render_success, TableRenderable};
use serde::Serialize;
use solana_pubkey::Pubkey;
use std::str::FromStr;

// ── Result types ────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct MarginStatusResult {
    pub collateral_balance: String,
    pub effective_collateral: String,
    pub portfolio_value: String,
    pub unrealized_pnl: String,
    pub initial_margin: String,
    pub maintenance_margin: String,
    pub risk_state: String,
    pub risk_tier: String,
    /// Most USDC withdrawable now. Spot collateral counts toward the margin
    /// check but never raises the USDC payout.
    pub available_to_withdraw: String,
    pub num_positions: usize,
    pub num_open_orders: usize,
    /// Discounted value of spot collateral counted in `effective_collateral`.
    pub spot_collateral_value: String,
    /// Spot collateral (such as native SOL) held alongside USDC.
    pub spot_collaterals: Vec<SpotCollateralBalance>,
}

impl TableRenderable for MarginStatusResult {
    fn render_table(&self) {
        println!("Margin Status:");
        println!("  Collateral balance: {}", self.collateral_balance);
        println!("  Effective collateral: {}", self.effective_collateral);
        println!("  Portfolio value: {}", self.portfolio_value);
        println!("  Unrealized PnL: {}", self.unrealized_pnl);
        println!("  Initial margin: {}", self.initial_margin);
        println!("  Maintenance margin: {}", self.maintenance_margin);
        println!("  Risk state: {}", self.risk_state);
        println!("  Risk tier: {}", self.risk_tier);
        println!("  Available to withdraw: {}", self.available_to_withdraw);
        render_spot_collaterals(&self.spot_collaterals);
        println!("  Open positions: {}", self.num_positions);
        println!("  Open orders: {}", self.num_open_orders);
    }
}

#[derive(Debug, Serialize)]
pub struct DepositWithdrawResult {
    pub action: String,
    pub asset: String,
    pub amount: f64,
    /// Exact amount in native atoms (quote lots for USDC, lamports for SOL).
    pub amount_atoms: u64,
    pub subaccount: u8,
    /// `instant`, `queued_request`, `queued_complete`, or `sweep_excess`.
    pub mode: String,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
    /// Spot deposits: remaining cap headroom before this deposit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headroom: Option<crate::commands::collateral::HeadroomCheck>,
    /// Spot withdrawals: margin-allowed maximum before this withdrawal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_withdrawable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl TableRenderable for DepositWithdrawResult {
    fn render_table(&self) {
        if self.dry_run {
            println!(
                "[DRY RUN] Would {} {} {} on subaccount {} ({}, {} instructions)",
                self.action,
                self.amount,
                self.asset,
                self.subaccount,
                self.mode,
                self.num_instructions
            );
        } else {
            println!(
                "{} {} {} on subaccount {} ({})",
                self.action, self.amount, self.asset, self.subaccount, self.mode
            );
            if let Some(sig) = &self.tx_signature {
                println!("  Tx: {}", sig);
            }
        }
        if let Some(h) = &self.headroom {
            println!("  Cap headroom before deposit: {} atoms", h.headroom_atoms);
        }
        if let Some(max) = &self.max_withdrawable {
            println!("  Max withdrawable: {} {}", max, self.asset);
        }
        if let Some(next) = &self.next_step {
            println!("  Next: {}", next);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TransferResult {
    pub from_subaccount: u8,
    pub to_subaccount: u8,
    pub asset: String,
    pub amount: f64,
    pub amount_atoms: u64,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
}

impl TableRenderable for TransferResult {
    fn render_table(&self) {
        if self.dry_run {
            println!(
                "[DRY RUN] Would transfer {} {} from subaccount {} to subaccount {}",
                self.amount, self.asset, self.from_subaccount, self.to_subaccount
            );
        } else {
            println!(
                "Transferred {} {} from subaccount {} to subaccount {}",
                self.amount, self.asset, self.from_subaccount, self.to_subaccount
            );
        }
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SweepResult {
    pub child_subaccount: u8,
    pub action: String,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
    /// Spot assets (hex indexes) swept alongside USDC.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub spot_assets_swept: Vec<String>,
    /// Quote debt (USDC) moved from cross-margin to the child first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_debt_covered: Option<String>,
}

impl TableRenderable for SweepResult {
    fn render_table(&self) {
        if self.dry_run {
            println!(
                "[DRY RUN] Would {} subaccount {}",
                self.action, self.child_subaccount
            );
        } else {
            println!("{}d subaccount {}", self.action, self.child_subaccount);
        }
        if !self.spot_assets_swept.is_empty() {
            println!("  Spot assets: {}", self.spot_assets_swept.join(", "));
        }
        if let Some(debt) = &self.quote_debt_covered {
            println!("  Covered quote debt: {} USDC", debt);
        }
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CollateralAssetsResult {
    pub assets: Vec<crate::commands::collateral::CollateralAssetRow>,
}

impl TableRenderable for CollateralAssetsResult {
    fn render_table(&self) {
        let rows: Vec<Vec<String>> = self
            .assets
            .iter()
            .map(|a| {
                let dash = || "-".to_string();
                vec![
                    a.symbol.clone(),
                    a.kind.clone(),
                    a.decimals.to_string(),
                    format!("{:.2}%", f64::from(a.current_ltv_bps) / 100.0),
                    a.global_cap.clone().unwrap_or_else(dash),
                    a.global_balance.clone().unwrap_or_else(dash),
                    a.new_trader_headroom.clone().unwrap_or_else(dash),
                    a.pricing.clone(),
                    if a.is_active { "yes" } else { "no" }.to_string(),
                ]
            })
            .collect();
        crate::output::table::render_table(
            &[
                "Asset",
                "Kind",
                "Dec",
                "LTV",
                "Global Cap",
                "Global Bal",
                "Headroom",
                "Pricing",
                "Active",
            ],
            rows,
        );
    }
}

#[derive(Debug, Serialize)]
pub struct SwapResult {
    pub from_asset: String,
    pub to_asset: String,
    pub amount: f64,
    pub amount_in_atoms: u64,
    pub expected_amount_out_atoms: u64,
    pub min_amount_out_atoms: u64,
    pub expected_amount_out: String,
    pub min_amount_out: String,
    pub price_impact_bps: u32,
    pub venue: String,
    pub preflight: crate::commands::collateral::SwapPreflight,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
}

impl TableRenderable for SwapResult {
    fn render_table(&self) {
        let prefix = if self.dry_run {
            "[DRY RUN] Would swap"
        } else {
            "Swapped"
        };
        println!(
            "{} {} {} -> ~{} {} (min {}, impact {} bps, via {})",
            prefix,
            self.amount,
            self.from_asset,
            self.expected_amount_out,
            self.to_asset,
            self.min_amount_out,
            self.price_impact_bps,
            self.venue
        );
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct LeverageTiersResult {
    pub symbol: String,
    pub tiers: Vec<LeverageTierInfo>,
}

#[derive(Debug, Serialize)]
pub struct LeverageTierInfo {
    pub max_leverage: String,
    pub max_size: String,
}

impl TableRenderable for LeverageTiersResult {
    fn render_table(&self) {
        println!("Leverage tiers for {}:", self.symbol);
        let rows: Vec<Vec<String>> = self
            .tiers
            .iter()
            .map(|t| vec![t.max_leverage.clone(), t.max_size.clone()])
            .collect();
        crate::output::table::render_table(&["Max Leverage", "Max Size"], rows);
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

fn resolve_authority(ctx: &AppContext) -> Result<Pubkey, VulcanError> {
    crate::commands::trade::resolve_authority(ctx)
}

// ── Execution ───────────────────────────────────────────────────────────

pub async fn execute_status_inner(ctx: &AppContext) -> Result<MarginStatusResult, VulcanError> {
    let (_, authority) = crate::commands::trade::resolve_authority_name(ctx)?;

    let traders =
        crate::commands::trader_state::fetch_computed_trader_views(ctx, &authority).await?;

    let trader = traders
        .iter()
        .find(|t| t.trader_subaccount_index == 0)
        .ok_or_else(|| {
            VulcanError::api(
                "NO_TRADER_ACCOUNT",
                "No registered trader account found. Use 'vulcan account register' first.",
            )
        })?;

    Ok(project_margin_status(trader))
}

pub(crate) fn project_margin_status(
    trader: &crate::commands::trader_state::ComputedTraderView,
) -> MarginStatusResult {
    MarginStatusResult {
        collateral_balance: trader.collateral_balance.ui.clone(),
        effective_collateral: trader.effective_collateral.ui.clone(),
        portfolio_value: trader.portfolio_value.ui.clone(),
        unrealized_pnl: trader.unrealized_pnl.ui.clone(),
        initial_margin: trader.initial_margin.ui.clone(),
        maintenance_margin: trader.maintenance_margin.ui.clone(),
        risk_state: trader.risk_state.clone(),
        risk_tier: trader.risk_tier.clone(),
        available_to_withdraw: trader.withdrawable_quote_collateral.ui.clone(),
        num_positions: trader.positions.len(),
        num_open_orders: trader.num_open_limit_orders + trader.num_open_conditional_orders,
        spot_collateral_value: trader.spot_collateral_value.ui.clone(),
        spot_collaterals: trader.spot_collaterals.clone(),
    }
}

/// Print spot collateral rows under a table view; prints nothing when empty.
pub(crate) fn render_spot_collaterals(spot_collaterals: &[SpotCollateralBalance]) {
    for spot in spot_collaterals {
        if spot.priced {
            println!(
                "  Spot collateral {}: {} (value ${}, counts ${} toward margin)",
                spot.symbol, spot.balance, spot.value_usd, spot.collateral_value_usd
            );
        } else {
            println!(
                "  Spot collateral {}: {} (no price; counts $0 toward margin)",
                spot.symbol, spot.balance
            );
        }
    }
}

/// A deposit or withdrawal of any accepted collateral.
#[derive(Debug, Clone)]
pub struct CollateralMoveRequest {
    /// Amount in token units of `asset`.
    pub amount: f64,
    pub asset: String,
    pub subaccount: u8,
    /// USDC withdrawals only: submit just the queued request phase.
    pub queued: bool,
}

impl CollateralMoveRequest {
    pub fn usdc(amount: f64) -> Self {
        Self {
            amount,
            asset: "USDC".to_string(),
            subaccount: 0,
            queued: false,
        }
    }
}

/// Resolve a collateral symbol; USDC needs no registry fetch, spot assets
/// read the live registry so caps and balances are current.
pub(crate) async fn resolve_asset(
    ctx: &AppContext,
    symbol: &str,
) -> Result<CollateralAsset, VulcanError> {
    if let Ok(asset) = resolve_collateral_asset(symbol, &[]) {
        return Ok(asset);
    }
    let registry = ctx.fetch_live_spot_collaterals().await?;
    resolve_collateral_asset(symbol, &registry.assets)
}

/// Trader PDA of `subaccount`, checking it is registered.
fn subaccount_pda(
    authority: &Pubkey,
    state: &TraderStateResponse,
    subaccount: u8,
) -> Result<Pubkey, VulcanError> {
    if state.trader.subaccount(subaccount).is_none() {
        return Err(VulcanError::validation(
            "SUBACCOUNT_NOT_FOUND",
            format!("Subaccount {} is not registered.", subaccount),
        ));
    }
    Ok(phoenix_rise::api::TraderKey::derive_pda(
        authority,
        state.trader_pda_index,
        subaccount,
    ))
}

fn require_active(asset: &CollateralAsset) -> Result<(), VulcanError> {
    if !asset.is_active() {
        return Err(VulcanError::validation(
            "COLLATERAL_ASSET_INACTIVE",
            format!("{} is not currently accepted as collateral", asset.symbol),
        ));
    }
    Ok(())
}

pub async fn execute_deposit_inner(
    ctx: &AppContext,
    req: &CollateralMoveRequest,
) -> Result<DepositWithdrawResult, VulcanError> {
    let asset = resolve_asset(ctx, &req.asset).await?;
    let amount_atoms = ui_amount_to_atoms(req.amount, asset.decimals)?;
    let (wallet, authority, default_pda) =
        crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;

    let mut headroom = None;
    let ixs = match asset.kind {
        CollateralKind::Usdc => {
            let trader_pda = if req.subaccount == 0 {
                default_pda
            } else {
                let state =
                    crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0)
                        .await?;
                subaccount_pda(&authority, &state, req.subaccount)?
            };
            ctx.tx_builder()
                .await?
                .build_deposit_funds(authority, trader_pda, req.amount)
                .map_err(|e| VulcanError::api("BUILD_DEPOSIT_FAILED", e.to_string()))?
        }
        CollateralKind::NativeSol | CollateralKind::Spl { .. } => {
            require_active(&asset)?;
            let asset_index = asset.asset_index.unwrap_or_default();
            let state =
                crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0)
                    .await?;
            let trader_pda = subaccount_pda(&authority, &state, req.subaccount)?;
            let (balance, max_balance) =
                subaccount_spot_balance(state.trader.subaccount(req.subaccount), asset_index);
            let caps = asset.caps().ok_or_else(|| {
                VulcanError::api("SPOT_COLLATERAL_METADATA_INVALID", "asset has no caps")
            })?;
            let check = check_deposit_headroom(caps, balance, max_balance, 0, amount_atoms);
            require_headroom(&check, &asset)?;
            headroom = Some(check);
            check_wallet_funds(ctx, &asset, authority, amount_atoms).await?;

            let builder = ctx.tx_builder().await?;
            match asset.kind {
                CollateralKind::NativeSol => builder
                    .build_deposit_native_sol(authority, trader_pda, amount_atoms)
                    .map_err(|e| VulcanError::api("BUILD_DEPOSIT_FAILED", e.to_string()))?,
                CollateralKind::Spl { mint } => builder
                    .build_deposit_spot(authority, trader_pda, mint, None, amount_atoms)
                    .map_err(|e| VulcanError::api("BUILD_DEPOSIT_FAILED", e.to_string()))?,
                CollateralKind::Usdc => unreachable!("handled above"),
            }
        }
    };

    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;
    Ok(DepositWithdrawResult {
        action: "deposit".to_string(),
        asset: asset.symbol,
        amount: req.amount,
        amount_atoms,
        subaccount: req.subaccount,
        mode: "instant".to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        headroom,
        max_withdrawable: None,
        next_step: None,
    })
}

/// Wallet-side funds check for a spot deposit. RPC failures fail a live
/// deposit but only skip the check on a dry run.
async fn check_wallet_funds(
    ctx: &AppContext,
    asset: &CollateralAsset,
    authority: Pubkey,
    amount_atoms: u64,
) -> Result<(), VulcanError> {
    let rpc = ctx.rpc_client_async();
    let fetched = match asset.kind {
        CollateralKind::NativeSol => rpc
            .get_balance(&authority)
            .await
            .map_err(|e| e.to_string())
            .map(|lamports| {
                crate::commands::collateral::check_native_sol_wallet_balance(
                    lamports,
                    amount_atoms,
                    crate::commands::collateral::NATIVE_SOL_FEE_RESERVE_LAMPORTS,
                )
            }),
        CollateralKind::Spl { mint } => {
            let ata = phoenix_rise::ix::prelude::get_associated_token_address(&authority, &mint)
                .map_err(|e| VulcanError::internal("ATA_DERIVE_FAILED", e.to_string()))?;
            match rpc.get_token_account_balance(&ata).await {
                Ok(balance) => Ok(crate::commands::collateral::check_wallet_token_balance(
                    asset,
                    balance.amount.parse().unwrap_or(0),
                    amount_atoms,
                )),
                Err(err) if err.to_string().contains("could not find account") => Ok(
                    crate::commands::collateral::check_wallet_token_balance(asset, 0, amount_atoms),
                ),
                Err(err) => Err(err.to_string()),
            }
        }
        CollateralKind::Usdc => return Ok(()),
    };
    match fetched {
        Ok(check) => check,
        Err(_) if ctx.dry_run => Ok(()),
        Err(err) => Err(VulcanError::network("WALLET_BALANCE_FETCH_FAILED", err)),
    }
}

pub async fn execute_withdraw_inner(
    ctx: &AppContext,
    req: &CollateralMoveRequest,
) -> Result<DepositWithdrawResult, VulcanError> {
    let asset = resolve_asset(ctx, &req.asset).await?;
    let amount_atoms = ui_amount_to_atoms(req.amount, asset.decimals)?;
    if req.queued && !asset.is_usdc() {
        return Err(VulcanError::validation(
            "QUEUED_WITHDRAW_USDC_ONLY",
            "--queued applies to USDC withdrawals only",
        ));
    }
    let (wallet, authority, default_pda) =
        crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;

    let mut mode = "instant";
    let mut next_step = None;
    let mut max_withdrawable = None;
    let ixs = match asset.kind {
        CollateralKind::Usdc => {
            let trader_pda = if req.subaccount == 0 {
                default_pda
            } else {
                let state =
                    crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0)
                        .await?;
                subaccount_pda(&authority, &state, req.subaccount)?
            };
            let instant_available = if req.queued {
                false
            } else {
                match ctx.http_client.exchange().get_status().await {
                    Ok(status) => status.withdrawals_available,
                    Err(err) => {
                        tracing::warn!("exchange status unavailable: {err}");
                        true
                    }
                }
            };
            if !req.queued && !instant_available {
                return Err(VulcanError::validation(
                    "INSTANT_WITHDRAWALS_UNAVAILABLE",
                    "Instant withdrawals are currently unavailable. Pass --queued (MCP: queued=true) to submit a queued withdrawal request, then run `vulcan margin withdraw-complete` once it is processed.",
                ));
            }
            let builder = ctx.tx_builder().await?;
            if req.queued {
                mode = "queued_request";
                next_step = Some(format!(
                    "After the queued withdrawal is processed, run `vulcan margin withdraw-complete {}` to convert it to USDC.",
                    req.amount
                ));
                builder
                    .build_request_withdraw_funds_base_units(authority, trader_pda, amount_atoms)
                    .map_err(|e| VulcanError::api("BUILD_WITHDRAW_FAILED", e.to_string()))?
            } else {
                builder
                    .build_withdraw_funds_base_units(authority, trader_pda, amount_atoms)
                    .map_err(|e| VulcanError::api("BUILD_WITHDRAW_FAILED", e.to_string()))?
            }
        }
        CollateralKind::NativeSol | CollateralKind::Spl { .. } => {
            let asset_index = asset.asset_index.unwrap_or_default();
            let views =
                crate::commands::trader_state::fetch_computed_trader_views(ctx, &authority).await?;
            let view = views
                .iter()
                .find(|v| v.trader_subaccount_index == req.subaccount)
                .ok_or_else(|| {
                    VulcanError::validation(
                        "SUBACCOUNT_NOT_FOUND",
                        format!("Subaccount {} is not registered.", req.subaccount),
                    )
                })?;
            let held = view
                .spot_collaterals
                .iter()
                .find(|s| s.asset_index == asset_index)
                .ok_or_else(|| {
                    VulcanError::validation(
                        "NO_SPOT_BALANCE",
                        format!(
                            "Subaccount {} holds no {} collateral",
                            req.subaccount, asset.symbol
                        ),
                    )
                })?;
            if let Some(max) = held.max_withdrawable_atoms {
                check_spot_withdrawable(&asset, amount_atoms, max)?;
            }
            max_withdrawable = held.max_withdrawable.clone();
            let trader_pda = phoenix_rise::api::TraderKey::derive_pda(
                &authority,
                view.trader_pda_index,
                req.subaccount,
            );
            let builder = ctx.tx_builder().await?;
            let action = spot_withdraw_action(amount_atoms);
            match asset.kind {
                CollateralKind::NativeSol => builder
                    .build_withdraw_native_sol(authority, trader_pda, None, action)
                    .map_err(|e| VulcanError::api("BUILD_WITHDRAW_FAILED", e.to_string()))?,
                CollateralKind::Spl { mint } => builder
                    .build_withdraw_spot(authority, trader_pda, mint, None, action, false)
                    .map_err(|e| VulcanError::api("BUILD_WITHDRAW_FAILED", e.to_string()))?,
                CollateralKind::Usdc => unreachable!("handled above"),
            }
        }
    };

    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;
    Ok(DepositWithdrawResult {
        action: "withdraw".to_string(),
        asset: asset.symbol,
        amount: req.amount,
        amount_atoms,
        subaccount: req.subaccount,
        mode: mode.to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        headroom: None,
        max_withdrawable,
        next_step,
    })
}

/// Back-compat wrapper: USDC deposit/withdraw on cross-margin.
pub async fn execute_deposit_withdraw_inner(
    ctx: &AppContext,
    amount: f64,
    is_deposit: bool,
) -> Result<DepositWithdrawResult, VulcanError> {
    let req = CollateralMoveRequest::usdc(amount);
    if is_deposit {
        execute_deposit_inner(ctx, &req).await
    } else {
        execute_withdraw_inner(ctx, &req).await
    }
}

/// Convert Phoenix collateral tokens from a processed queued withdrawal back
/// to USDC. Defaults to the wallet's whole Phoenix-token balance.
pub async fn execute_withdraw_complete_inner(
    ctx: &AppContext,
    amount: Option<f64>,
) -> Result<DepositWithdrawResult, VulcanError> {
    let (wallet, authority, _) = crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;
    let amount_atoms = match amount {
        Some(amount) => ui_amount_to_atoms(amount, USDC_DECIMALS)?,
        None => {
            let metadata = ctx.metadata().await?;
            let canonical = Pubkey::from_str(&metadata.keys().canonical_mint)
                .map_err(|e| VulcanError::api("INVALID_CANONICAL_MINT", e.to_string()))?;
            let ata =
                phoenix_rise::ix::prelude::get_associated_token_address(&authority, &canonical)
                    .map_err(|e| VulcanError::internal("ATA_DERIVE_FAILED", e.to_string()))?;
            let balance = ctx
                .rpc_client_async()
                .get_token_account_balance(&ata)
                .await
                .map_err(|e| VulcanError::network("WALLET_BALANCE_FETCH_FAILED", e.to_string()))?;
            balance.amount.parse::<u64>().unwrap_or(0)
        }
    };
    if amount_atoms == 0 {
        return Err(VulcanError::validation(
            "NOTHING_TO_COMPLETE",
            "No processed queued withdrawal: the wallet holds no Phoenix collateral tokens to convert.",
        ));
    }
    let ixs = ctx
        .tx_builder()
        .await?
        .build_complete_withdraw_funds_base_units(authority, amount_atoms)
        .map_err(|e| VulcanError::api("BUILD_WITHDRAW_FAILED", e.to_string()))?;
    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;
    Ok(DepositWithdrawResult {
        action: "withdraw".to_string(),
        asset: "USDC".to_string(),
        amount: amount_atoms as f64 / 1_000_000.0,
        amount_atoms,
        subaccount: 0,
        mode: "queued_complete".to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        headroom: None,
        max_withdrawable: None,
        next_step: None,
    })
}

/// Sync a spot asset and withdraw any uncounted excess to the wallet.
pub async fn execute_sweep_excess_inner(
    ctx: &AppContext,
    asset_symbol: &str,
    subaccount: u8,
) -> Result<DepositWithdrawResult, VulcanError> {
    let asset = resolve_asset(ctx, asset_symbol).await?;
    let token = asset.require_token()?;
    let (wallet, authority, _) = crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;
    let state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    let trader_pda = subaccount_pda(&authority, &state, subaccount)?;
    let ixs = ctx
        .tx_builder()
        .await?
        .build_sweep_excess_collateral(authority, trader_pda, token)
        .map_err(|e| VulcanError::api("BUILD_SWEEP_FAILED", e.to_string()))?;
    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;
    Ok(DepositWithdrawResult {
        action: "sweep".to_string(),
        asset: asset.symbol,
        amount: 0.0,
        amount_atoms: 0,
        subaccount,
        mode: "sweep_excess".to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        headroom: None,
        max_withdrawable: None,
        next_step: None,
    })
}

/// Transfer `amount` of `asset_symbol` between two subaccounts.
pub async fn execute_transfer_asset_inner(
    ctx: &AppContext,
    asset_symbol: &str,
    amount: f64,
    from: u8,
    to: u8,
) -> Result<TransferResult, VulcanError> {
    if from == to {
        return Err(VulcanError::validation(
            "INVALID_SUBACCOUNT",
            "Source and destination subaccounts must differ.",
        ));
    }
    let asset = resolve_asset(ctx, asset_symbol).await?;
    let amount_atoms = ui_amount_to_atoms(amount, asset.decimals)?;
    let (wallet, authority, _) = crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;
    let builder = ctx.tx_builder().await?;

    let ixs = match asset.token() {
        None => {
            let trader_state =
                crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0)
                    .await?;
            let pda_index = trader_state.trader_pda_index;
            let src_pda = phoenix_rise::api::TraderKey::derive_pda(&authority, pda_index, from);
            let dst_pda = phoenix_rise::api::TraderKey::derive_pda(&authority, pda_index, to);
            builder
                .build_transfer_collateral(authority, src_pda, dst_pda, amount)
                .map_err(|e| VulcanError::api("BUILD_TRANSFER_FAILED", e.to_string()))?
        }
        Some(token) => {
            require_active(&asset)?;
            let asset_index = asset.asset_index.unwrap_or_default();
            let views =
                crate::commands::trader_state::fetch_computed_trader_views(ctx, &authority).await?;
            let src = views
                .iter()
                .find(|v| v.trader_subaccount_index == from)
                .ok_or_else(|| {
                    VulcanError::validation(
                        "SUBACCOUNT_NOT_FOUND",
                        format!("Subaccount {} is not registered.", from),
                    )
                })?;
            let held = src
                .spot_collaterals
                .iter()
                .find(|s| s.asset_index == asset_index)
                .ok_or_else(|| {
                    VulcanError::validation(
                        "NO_SPOT_BALANCE",
                        format!("Subaccount {} holds no {} collateral", from, asset.symbol),
                    )
                })?;
            if let Some(max) = held.max_withdrawable_atoms {
                check_spot_withdrawable(&asset, amount_atoms, max)?;
            }
            let pda_index = src.trader_pda_index;
            let src_pda = phoenix_rise::api::TraderKey::derive_pda(&authority, pda_index, from);
            let dst_pda = phoenix_rise::api::TraderKey::derive_pda(&authority, pda_index, to);
            builder
                .build_transfer_spot_collateral(authority, src_pda, dst_pda, token, amount_atoms)
                .map_err(|e| VulcanError::api("BUILD_TRANSFER_FAILED", e.to_string()))?
        }
    };

    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;
    Ok(TransferResult {
        from_subaccount: from,
        to_subaccount: to,
        asset: asset.symbol,
        amount,
        amount_atoms,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
    })
}

/// Back-compat wrapper: USDC transfer between subaccounts.
pub async fn execute_transfer_inner(
    ctx: &AppContext,
    amount: f64,
    from: u8,
    to: u8,
) -> Result<TransferResult, VulcanError> {
    execute_transfer_asset_inner(ctx, "USDC", amount, from, to).await
}

pub async fn execute_transfer_child_to_parent_inner(
    ctx: &AppContext,
    child: u8,
    options: ChildSweepOptions,
) -> Result<SweepResult, VulcanError> {
    if child == 0 {
        return Err(VulcanError::validation(
            "INVALID_SUBACCOUNT",
            "Child subaccount must be greater than 0.",
        ));
    }

    let (wallet, authority, _) = crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;
    let trader_state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    let subaccount = trader_state.find_subaccount(child).ok_or_else(|| {
        VulcanError::validation(
            "SUBACCOUNT_NOT_FOUND",
            format!("Subaccount {} is not registered.", child),
        )
    })?;
    if let Some(reason) = trader_state.sweep_blocker(subaccount, None, options.cover_debt) {
        return Err(VulcanError::validation(
            "SWEEP_BLOCKED",
            format!("Cannot sweep subaccount {}: {}", child, reason),
        ));
    }

    let plan = plan_child_sweep(&trader_state.trader, child, options.cover_debt);
    let builder = ctx.tx_builder().await?;
    let ixs = child_sweep_ixs(&builder, &trader_state.trader, child, options)?;

    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;

    Ok(SweepResult {
        child_subaccount: child,
        action: "sweep".to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        spot_assets_swept: plan
            .spot_asset_indexes
            .iter()
            .map(|idx| format!("{idx:#x}"))
            .collect(),
        quote_debt_covered: (options.cover_debt && plan.quote_debt_lots > 0)
            .then(|| atoms_to_ui_string(plan.quote_debt_lots, USDC_DECIMALS)),
    })
}

/// Accepted collateral assets from the live registry.
pub async fn execute_assets_inner(ctx: &AppContext) -> Result<CollateralAssetsResult, VulcanError> {
    let registry = ctx.fetch_live_spot_collaterals().await?;
    Ok(CollateralAssetsResult {
        assets: crate::commands::collateral::collateral_asset_rows(&registry.assets),
    })
}

/// A cross-margin collateral swap.
#[derive(Debug, Clone)]
pub struct SwapRequest {
    pub from: String,
    pub to: String,
    pub amount: f64,
    pub subaccount: u8,
    pub slippage_bps: Option<u16>,
    pub priority_fee_micro_lamports: Option<u64>,
}

pub async fn execute_swap_inner(
    ctx: &AppContext,
    req: &SwapRequest,
) -> Result<SwapResult, VulcanError> {
    use phoenix_rise::types::prelude::BuildSwapTransactionRequest;
    if req.subaccount != 0 {
        return Err(VulcanError::validation(
            "SWAP_CROSS_MARGIN_ONLY",
            "Collateral swaps are supported on the cross-margin subaccount (0) only.",
        ));
    }
    let registry = ctx.fetch_live_spot_collaterals().await?;
    let input = resolve_collateral_asset(&req.from, &registry.assets)?;
    let output = resolve_collateral_asset(&req.to, &registry.assets)?;
    if input.swap_side() == output.swap_side() {
        return Err(VulcanError::validation(
            "SWAP_SAME_ASSET",
            "--from and --to must be different assets.",
        ));
    }
    require_active(&output)?;
    let amount_atoms = ui_amount_to_atoms(req.amount, input.decimals)?;
    let slippage_bps = match req.slippage_bps {
        Some(bps) => bps,
        None => u16::try_from(ctx.config.trading.default_slippage_bps).unwrap_or(u16::MAX),
    };
    if slippage_bps == 0 || slippage_bps >= 10_000 {
        return Err(VulcanError::validation(
            "INVALID_SLIPPAGE",
            format!("slippage must be between 1 and 9999 bps, got {slippage_bps}"),
        ));
    }

    let (wallet, authority, _) = crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;
    let (state, metadata) =
        crate::commands::trader_state::fetch_hydrated_trader_state(ctx, &authority, 0).await?;
    let subaccount = state.trader.subaccount(0).ok_or_else(|| {
        VulcanError::api(
            "NO_TRADER_ACCOUNT",
            "No registered trader account found. Use 'vulcan account register' first.",
        )
    })?;
    let portfolio = state
        .trader
        .subaccount_portfolio(0, &metadata)
        .ok_or_else(|| {
            VulcanError::api("SWAP_PREFLIGHT_FAILED", "missing cross-margin portfolio")
        })?;

    let request = BuildSwapTransactionRequest {
        authority: authority.to_string(),
        position_authority: None,
        asset_in: input.swap_asset(),
        asset_out: output.swap_asset(),
        amount_atoms: Some(amount_atoms),
        quantity: None,
        trader_pda_index: Some(state.trader_pda_index),
        trader_subaccount_index: Some(0),
        fee_payer: None,
        slippage_bps: Some(slippage_bps),
        venue: None,
        collateral_amount_atoms: None,
        compute_unit_price_micro_lamports: req.priority_fee_micro_lamports,
        transaction_version: Some(0),
    };
    let response = ctx
        .http_client
        .collateral()
        .build_swap_transaction(&request)
        .await
        .map_err(|e| VulcanError::api("SWAP_BUILD_FAILED", e.to_string()))?;

    crate::commands::collateral::check_swap_quote(
        amount_atoms,
        response.swap_native_amount_in_atoms,
        response.expected_amount_out_atoms,
        response.min_amount_out_atoms,
        slippage_bps,
    )?;
    let preflight = crate::commands::collateral::swap_preflight(
        &portfolio,
        subaccount,
        &metadata,
        &input,
        &output,
        response.swap_native_amount_in_atoms,
        response.min_amount_out_atoms,
    )?;
    if !preflight.allowed {
        return Err(VulcanError::validation(
            "SWAP_PREFLIGHT_REJECTED",
            format!(
                "Swap rejected by local margin preflight: {}",
                preflight.reason.as_deref().unwrap_or("not allowed")
            ),
        ));
    }
    if response.transaction_version != 0 {
        return Err(VulcanError::api(
            "SWAP_TX_INVALID",
            format!(
                "expected a v0 transaction, got version {}",
                response.transaction_version
            ),
        ));
    }
    let vtx = crate::commands::collateral::decode_versioned_transaction(&response.transaction)?;
    crate::commands::collateral::validate_prebuilt_transaction(&vtx, &authority)?;
    let lookup_tables = fetch_swap_lookup_tables(ctx, &vtx).await?;
    let expected = crate::commands::collateral::ExpectedSwap {
        authority,
        trader_pda: phoenix_rise::api::TraderKey::derive_pda(&authority, state.trader_pda_index, 0),
        input: input.kind,
        output: output.kind,
        amount_in_atoms: response.swap_native_amount_in_atoms,
        min_amount_out_atoms: response.min_amount_out_atoms,
        compute_unit_price_micro_lamports: req.priority_fee_micro_lamports,
    };
    crate::commands::collateral::validate_swap_v0_transaction(&vtx, &lookup_tables, &expected)?;
    let sig = crate::commands::trade::send_prebuilt_or_dry_run(ctx, vtx, &wallet).await?;

    Ok(SwapResult {
        from_asset: input.symbol.clone(),
        to_asset: output.symbol.clone(),
        amount: req.amount,
        amount_in_atoms: response.swap_native_amount_in_atoms,
        expected_amount_out_atoms: response.expected_amount_out_atoms,
        min_amount_out_atoms: response.min_amount_out_atoms,
        expected_amount_out: atoms_to_ui_string(
            response.expected_amount_out_atoms,
            output.decimals,
        ),
        min_amount_out: atoms_to_ui_string(response.min_amount_out_atoms, output.decimals),
        price_impact_bps: response.price_impact_bps,
        venue: response.venue,
        preflight,
        dry_run: ctx.dry_run,
        tx_signature: sig,
    })
}

/// Fetch the contents of every address lookup table a v0 swap message
/// references, so the swap validator can resolve loaded accounts.
async fn fetch_swap_lookup_tables(
    ctx: &AppContext,
    vtx: &solana_sdk::transaction::VersionedTransaction,
) -> Result<Vec<(Pubkey, Vec<Pubkey>)>, VulcanError> {
    use solana_address_lookup_table_interface::state::AddressLookupTable;
    let Some(lookups) = vtx.message.address_table_lookups() else {
        return Ok(Vec::new());
    };
    if lookups.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<Pubkey> = lookups.iter().map(|l| l.account_key).collect();
    let accounts = ctx
        .rpc_client_async()
        .get_multiple_accounts(&keys)
        .await
        .map_err(|e| VulcanError::network("SWAP_LOOKUP_TABLE_FETCH_FAILED", e.to_string()))?;
    keys.into_iter()
        .zip(accounts)
        .map(|(key, account)| {
            let account = account.ok_or_else(|| {
                VulcanError::api(
                    "SWAP_TX_INVALID",
                    format!("lookup table {key} does not exist"),
                )
            })?;
            if account.owner != solana_address_lookup_table_interface::program::id() {
                return Err(VulcanError::api(
                    "SWAP_TX_INVALID",
                    format!("lookup table {key} is not owned by the lookup table program"),
                ));
            }
            let table = AddressLookupTable::deserialize(&account.data).map_err(|e| {
                VulcanError::api("SWAP_TX_INVALID", format!("lookup table {key}: {e}"))
            })?;
            Ok((key, table.addresses.to_vec()))
        })
        .collect()
}

pub async fn execute_sync_parent_to_child_inner(
    ctx: &AppContext,
    child: u8,
) -> Result<SweepResult, VulcanError> {
    if child == 0 {
        return Err(VulcanError::validation(
            "INVALID_SUBACCOUNT",
            "Child subaccount must be greater than 0.",
        ));
    }

    let (wallet, authority, _) = crate::commands::trade::resolve_wallet_and_pda(ctx, None).await?;
    let trader_state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    if !trader_state.has_cross_margin_subaccount() {
        return Err(VulcanError::api(
            "NO_PARENT_TRADER_ACCOUNT",
            "Register the cross-margin trader account before syncing child subaccounts.",
        ));
    }
    if trader_state.find_subaccount(child).is_none() {
        return Err(VulcanError::validation(
            "SUBACCOUNT_NOT_FOUND",
            format!("Subaccount {} is not registered.", child),
        ));
    }

    let builder = ctx.tx_builder().await?;

    let parent_pda =
        phoenix_rise::api::TraderKey::derive_pda(&authority, trader_state.trader_pda_index, 0);
    let child_pda =
        phoenix_rise::api::TraderKey::derive_pda(&authority, trader_state.trader_pda_index, child);

    let ixs = builder
        .build_sync_parent_to_child(authority, parent_pda, child_pda)
        .map_err(|e| VulcanError::api("BUILD_SYNC_FAILED", e.to_string()))?;

    let num_ixs = ixs.len();
    let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;

    Ok(SweepResult {
        child_subaccount: child,
        action: "sync parent-to-child".to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        spot_assets_swept: Vec::new(),
        quote_debt_covered: None,
    })
}

pub async fn execute_add_collateral_inner(
    ctx: &AppContext,
    symbol: &str,
    amount: f64,
    asset: &str,
) -> Result<TransferResult, VulcanError> {
    let symbol_upper = symbol.to_ascii_uppercase();
    let authority = resolve_authority(ctx)?;
    let trader_state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    let (subaccount, _) = trader_state
        .find_position(&symbol_upper)
        .filter(|(subaccount, _)| subaccount.subaccount_index > 0)
        .ok_or_else(|| {
            VulcanError::validation(
                "NO_ISOLATED_POSITION",
                format!("No isolated position found for '{}'", symbol),
            )
        })?;
    let sub_idx = subaccount.subaccount_index;
    execute_transfer_asset_inner(ctx, asset, amount, 0, sub_idx).await
}

pub async fn execute_leverage_tiers_inner(
    ctx: &AppContext,
    symbol: &str,
) -> Result<LeverageTiersResult, VulcanError> {
    let metadata = ctx.metadata().await?;
    let symbol_upper = symbol.to_ascii_uppercase();
    let market = metadata.get_market(&symbol_upper).ok_or_else(|| {
        VulcanError::validation("UNKNOWN_MARKET", format!("Unknown market: {}", symbol))
    })?;

    let calc = crate::commands::sizing::market_calculator(metadata, &symbol_upper)?;
    let tiers: Vec<LeverageTierInfo> = market
        .leverage_tiers
        .iter()
        .map(|t| {
            // Exact for negative base-lot decimals, where one lot is many tokens.
            let max_size_str =
                crate::commands::sizing::base_lots_to_token_string(calc, t.max_size_base_lots);
            LeverageTierInfo {
                max_leverage: format!("{:.1}x", t.max_leverage),
                max_size: max_size_str,
            }
        })
        .collect();

    Ok(LeverageTiersResult {
        symbol: symbol_upper,
        tiers,
    })
}

pub async fn execute(ctx: &AppContext, cmd: MarginCommand) -> Result<(), VulcanError> {
    match cmd {
        MarginCommand::Status => {
            let result = execute_status_inner(ctx).await?;
            render_success(ctx.output_format, &result, serde_json::Value::Null);

            if ctx.watch {
                let authority = resolve_authority(ctx)?;
                crate::watch::watch_loop(
                    ctx,
                    crate::watch::WatchKind::TraderState(authority),
                    || async {
                        let result = execute_status_inner(ctx).await?;
                        render_success(ctx.output_format, &result, serde_json::Value::Null);
                        Ok(())
                    },
                )
                .await?;
            }
            Ok(())
        }

        MarginCommand::Assets => {
            let result = execute_assets_inner(ctx).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin assets" }),
            );
            Ok(())
        }

        MarginCommand::Deposit {
            amount,
            asset,
            subaccount,
        } => {
            require_confirmation(ctx, "deposit")?;
            let req = CollateralMoveRequest {
                amount,
                asset,
                subaccount,
                queued: false,
            };
            let result = execute_deposit_inner(ctx, &req).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin deposit", "amount": amount, "asset": result.asset, "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::Withdraw {
            amount,
            asset,
            subaccount,
            queued,
        } => {
            require_confirmation(ctx, "withdrawal")?;
            let req = CollateralMoveRequest {
                amount,
                asset,
                subaccount,
                queued,
            };
            let result = execute_withdraw_inner(ctx, &req).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin withdraw", "amount": amount, "asset": result.asset, "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::WithdrawComplete { amount } => {
            require_confirmation(ctx, "withdrawal completion")?;
            let result = execute_withdraw_complete_inner(ctx, amount).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin withdraw-complete", "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::SweepExcess { asset, subaccount } => {
            require_confirmation(ctx, "excess sweep")?;
            let result = execute_sweep_excess_inner(ctx, &asset, subaccount).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin sweep-excess", "asset": asset, "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::Swap {
            from,
            to,
            amount,
            subaccount,
            slippage_bps,
            priority_fee,
        } => {
            require_confirmation(ctx, "swap")?;
            let req = SwapRequest {
                from,
                to,
                amount,
                subaccount,
                slippage_bps,
                priority_fee_micro_lamports: priority_fee,
            };
            let result = execute_swap_inner(ctx, &req).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin swap", "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::Transfer {
            amount,
            from,
            to,
            asset,
        } => {
            require_confirmation(ctx, "transfer")?;
            let result = execute_transfer_asset_inner(ctx, &asset, amount, from, to).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin transfer", "amount": amount, "asset": result.asset, "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::TransferChildToParent {
            child,
            no_cover_debt,
            skip_realloc_trader,
        } => {
            require_confirmation(ctx, "sweep")?;
            let options = ChildSweepOptions {
                cover_debt: !no_cover_debt,
                skip_realloc_trader,
            };
            let result = execute_transfer_child_to_parent_inner(ctx, child, options).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin transfer-child-to-parent", "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::SyncParentToChild { child } => {
            if !ctx.yes && !ctx.dry_run {
                return Err(VulcanError::validation(
                    "CONFIRMATION_REQUIRED",
                    "Pass --yes to confirm sync, or --dry-run to simulate",
                ));
            }
            let result = execute_sync_parent_to_child_inner(ctx, child).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin sync-parent-to-child", "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::AddCollateral {
            symbol,
            amount,
            asset,
        } => {
            require_confirmation(ctx, "collateral addition")?;
            let result = execute_add_collateral_inner(ctx, &symbol, amount, &asset).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin add-collateral", "symbol": symbol, "amount": amount, "asset": result.asset, "dry_run": ctx.dry_run }),
            );
            Ok(())
        }

        MarginCommand::LeverageTiers { symbol } => {
            let result = execute_leverage_tiers_inner(ctx, &symbol).await?;
            render_success(
                ctx.output_format,
                &result,
                serde_json::json!({ "command": "margin leverage-tiers", "symbol": symbol }),
            );
            Ok(())
        }
    }
}

fn require_confirmation(ctx: &AppContext, action: &str) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            format!("Pass --yes to confirm {}, or --dry-run to simulate", action),
        ));
    }
    Ok(())
}
