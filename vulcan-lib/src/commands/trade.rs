//! Trade command execution.

use crate::cli::trade::TradeCommand;
use crate::context::AppContext;
use crate::error::VulcanError;
use crate::output::{render_success, TableRenderable};
use crate::wallet::ResolvedSigner;
use phoenix_rise::api::{Trader, TraderKey};
use phoenix_rise::{
    core::{BracketLeg, BracketLegOrders, BracketLegSize},
    ix::types::{IsolatedCollateralFlow, OrderFlags, Side},
};
use serde::Serialize;
use solana_keychain::SignTransactionResult;
use solana_pubkey::Pubkey;
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

const DEFAULT_CONDITIONAL_ORDERS_CAPACITY: u8 = 8;

// ── Result types ────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct OrderResult {
    pub action: String,
    pub symbol: String,
    pub side: String,
    pub size: f64,
    pub price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subaccount_index: Option<u8>,
    pub tp: Option<f64>,
    pub sl: Option<f64>,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
    /// Mid price at quote time, set when sizing was specified as notional_usdc.
    /// Actual fill price may differ by spread and market impact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quoted_mark: Option<f64>,
    /// Market orders: slippage bound applied, in basis points from the mid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slippage_bps: Option<u32>,
    /// Market orders: worst acceptable fill price (the order's limit price).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_price: Option<f64>,
}

impl TableRenderable for OrderResult {
    fn render_table(&self) {
        if self.dry_run {
            println!("[DRY RUN] Would place {} order:", self.action);
        } else {
            println!("Order placed:");
        }
        println!("  Symbol: {}", self.symbol);
        println!("  Side: {}", self.side);
        println!("  Size: {} base lots", self.size);
        if let Some(subaccount_index) = self.subaccount_index {
            println!("  Subaccount: {}", subaccount_index);
        }
        if let Some(p) = self.price {
            println!("  Price: ${:.2}", p);
        }
        if let (Some(worst), Some(bps)) = (self.worst_price, self.slippage_bps) {
            println!("  Worst price: ${:.4} ({} bps slippage bound)", worst, bps);
        }
        if let Some(tp) = self.tp {
            println!("  Take profit: ${:.2}", tp);
        }
        if let Some(sl) = self.sl {
            println!("  Stop loss: ${:.2}", sl);
        }
        println!("  Instructions: {}", self.num_instructions);
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

/// Single leg of a multi-limit order. Each leg may carry its own optional
/// per-leg take-profit / stop-loss; when set, the multi-limit submission falls
/// back to building N individual limit-order instructions (each with its own
/// bracket) bundled into one transaction.
#[derive(Debug, Clone)]
pub struct MultiLimitLeg {
    pub price: f64,
    pub size_lots: u64,
    pub tp: Option<f64>,
    pub sl: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct MultiLimitOrderEntry {
    pub side: String,
    pub price: f64,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct MultiLimitOrderResult {
    pub action: String,
    pub symbol: String,
    pub bids: Vec<MultiLimitOrderEntry>,
    pub asks: Vec<MultiLimitOrderEntry>,
    pub slide: bool,
    pub reduce_only: bool,
    /// True when any leg carried tp/sl and the submission expanded to per-leg
    /// limit-order instructions instead of the single multi-limit instruction.
    pub per_leg_brackets: bool,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
}

impl TableRenderable for MultiLimitOrderResult {
    fn render_table(&self) {
        if self.dry_run {
            println!("[DRY RUN] Would place multi-limit order:");
        } else {
            println!("Multi-limit order placed:");
        }
        println!("  Symbol: {}", self.symbol);
        println!("  Bids: {}", self.bids.len());
        for b in &self.bids {
            print!("    ${:.4} × {} lots", b.price, b.size);
            if let Some(tp) = b.tp {
                print!("  tp=${:.4}", tp);
            }
            if let Some(sl) = b.sl {
                print!("  sl=${:.4}", sl);
            }
            println!();
        }
        println!("  Asks: {}", self.asks.len());
        for a in &self.asks {
            print!("    ${:.4} × {} lots", a.price, a.size);
            if let Some(tp) = a.tp {
                print!("  tp=${:.4}", tp);
            }
            if let Some(sl) = a.sl {
                print!("  sl=${:.4}", sl);
            }
            println!();
        }
        println!("  Slide: {}", self.slide);
        if self.per_leg_brackets {
            println!("  Per-leg brackets: yes");
        }
        println!("  Instructions: {}", self.num_instructions);
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CancelResult {
    pub symbol: String,
    pub cancelled_ids: Vec<String>,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
}

impl TableRenderable for CancelResult {
    fn render_table(&self) {
        if self.dry_run {
            println!(
                "[DRY RUN] Would cancel {} orders on {}",
                self.cancelled_ids.len(),
                self.symbol
            );
        } else {
            println!(
                "Cancelled {} orders on {}",
                self.cancelled_ids.len(),
                self.symbol
            );
        }
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CancelAllMarketsResult {
    pub per_market: Vec<CancelResult>,
    /// Markets whose cancellation failed; `per_market` keeps the ones that
    /// succeeded.
    pub failed: Vec<BatchItemFailure>,
    pub total_cancelled: usize,
    pub markets_touched: usize,
    pub dry_run: bool,
}

impl TableRenderable for CancelAllMarketsResult {
    fn render_table(&self) {
        if self.per_market.is_empty() && self.failed.is_empty() {
            println!("No open orders to cancel.");
            return;
        }
        if self.dry_run {
            println!(
                "[DRY RUN] Would cancel {} orders across {} markets:",
                self.total_cancelled, self.markets_touched
            );
        } else {
            println!(
                "Cancelled {} orders across {} markets:",
                self.total_cancelled, self.markets_touched
            );
        }
        for r in &self.per_market {
            print!("  {} — {} orders", r.symbol, r.cancelled_ids.len());
            if let Some(sig) = &r.tx_signature {
                print!("  tx: {}", sig);
            }
            println!();
        }
        for f in &self.failed {
            println!("  {} — FAILED [{}]: {}", f.symbol, f.code, f.message);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct OrderInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subaccount_index: Option<u8>,
    pub symbol: String,
    pub side: String,
    pub order_id: String,
    pub price: String,
    pub size_remaining: String,
    pub initial_size: String,
    pub reduce_only: bool,
    pub is_stop_loss: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_take_profit: bool,
}

#[derive(Debug, Serialize)]
pub struct OrdersResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub orders: Vec<OrderInfo>,
}

impl TableRenderable for OrdersResult {
    fn render_table(&self) {
        if self.orders.is_empty() {
            match &self.symbol {
                Some(s) => println!("No open orders for {}.", s),
                None => println!("No open orders."),
            }
            return;
        }
        let show_symbol = self.symbol.is_none();
        let show_subaccount = self.orders.iter().any(|o| o.subaccount_index.is_some());
        let mut headers = vec!["Order ID", "Side", "Price", "Remaining", "Initial", "Flags"];
        if show_subaccount {
            headers.insert(0, "Subaccount");
        }
        if show_symbol {
            headers.insert(0, "Symbol");
        }
        let rows: Vec<Vec<String>> = self
            .orders
            .iter()
            .map(|o| {
                let mut flags = Vec::new();
                if o.reduce_only {
                    flags.push("RO");
                }
                if o.is_stop_loss {
                    flags.push("SL");
                }
                if o.is_take_profit {
                    flags.push("TP");
                }
                let mut row = Vec::new();
                if show_symbol {
                    row.push(o.symbol.clone());
                }
                if show_subaccount {
                    row.push(
                        o.subaccount_index
                            .map(|index| index.to_string())
                            .unwrap_or_else(|| "0".to_string()),
                    );
                }
                row.extend([
                    o.order_id.clone(),
                    o.side.clone(),
                    o.price.clone(),
                    o.size_remaining.clone(),
                    o.initial_size.clone(),
                    flags.join(","),
                ]);
                row
            })
            .collect();
        crate::output::table::render_table(&headers, rows);
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

/// Get wallet password from VULCAN_WALLET_PASSWORD env var, or prompt via stderr.
pub fn prompt_password() -> Result<String, VulcanError> {
    if let Ok(pw) = std::env::var("VULCAN_WALLET_PASSWORD") {
        return Ok(pw);
    }
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Err(VulcanError::auth(
            "WALLET_PASSWORD_REQUIRED",
            "Wallet password is required for live signing. Non-interactive agent shells cannot answer wallet prompts. If MCP is already configured (check with `vulcan agent mcp doctor --target <claude|cursor|codex|agentskills> --scope user`): restart the agent client so Vulcan inherits the env. If MCP is NOT yet configured: run `vulcan agent mcp install --target <…> --scope user --dangerous` and restart the client. `vulcan agent live-ready --target <…> --scope user -o json` reports readiness but does not install anything. CLI fallback requires VULCAN_WALLET_PASSWORD to be set before starting the command.",
        ));
    }
    eprint!("Wallet password: ");
    rpassword::read_password().map_err(|e| {
        VulcanError::io(
            "PASSWORD_READ_FAILED",
            format!(
                "{}. Set VULCAN_WALLET_PASSWORD or run from an interactive terminal.",
                e
            ),
        )
    })
}

/// Resolve the wallet and trader PDA for trading commands.
/// If a session wallet is available (MCP mode), use it directly.
/// Per-call `wallet_override` wins over the global CLI `--wallet` flag, which wins over the default wallet.
pub async fn resolve_wallet_and_pda(
    ctx: &AppContext,
    wallet_override: Option<&str>,
) -> Result<(ResolvedSigner, Pubkey, Pubkey), VulcanError> {
    // MCP session wallet path — no password prompt needed
    if let Some(sw) = &ctx.session_wallet {
        let wallet = sw.resolved_signer();
        return Ok((wallet, sw.authority, sw.trader_pda));
    }

    let chosen_name = wallet_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| ctx.wallet_override.clone());

    let wallet_name = match chosen_name {
        Some(name) => {
            if !ctx.wallet_store.exists(&name) {
                return Err(VulcanError::auth(
                    "WALLET_NOT_FOUND",
                    format!(
                        "Wallet '{}' not found. Use `vulcan wallet list` for stored names.",
                        name
                    ),
                ));
            }
            name
        }
        None => ctx
            .wallet_store
            .default_wallet()
            .map_err(|e| VulcanError::config("CONFIG_ERROR", e.to_string()))?
            .ok_or_else(|| {
                VulcanError::config(
                    "NO_DEFAULT_WALLET",
                    "No default wallet set. Use 'vulcan wallet set-default <NAME>' or pass --wallet <NAME>",
                )
            })?,
    };

    let wallet_file = ctx
        .wallet_store
        .load(&wallet_name)
        .map_err(|e| VulcanError::auth("WALLET_NOT_FOUND", e.to_string()))?;

    let authority = Pubkey::from_str(&wallet_file.public_key)
        .map_err(|e| VulcanError::validation("INVALID_PUBKEY", e.to_string()))?;

    // Default trader PDA: pda_index=0, subaccount_index=0 (cross-margin)
    let trader_key = phoenix_rise::api::TraderKey::new(authority);
    let trader_pda = trader_key.pda();

    if ctx.dry_run {
        let wallet = ResolvedSigner::dry_run(wallet_name, authority);
        return Ok((wallet, authority, trader_pda));
    }

    let password = if wallet_file.is_local_encrypted() {
        Some(prompt_password()?)
    } else {
        None
    };
    let wallet = ResolvedSigner::from_wallet_file(&wallet_file, password.as_deref()).await?;

    Ok((wallet, authority, trader_pda))
}

/// Resolve the active authority pubkey (no decryption needed).
/// MCP requests use the pre-unlocked session wallet; CLI falls back to `--wallet` or the default wallet.
pub(crate) fn resolve_authority_name(ctx: &AppContext) -> Result<(String, Pubkey), VulcanError> {
    if let Some(sw) = &ctx.session_wallet {
        return Ok((sw.wallet_name.clone(), sw.authority));
    }

    let wallet_name = if let Some(name) = &ctx.wallet_override {
        if !ctx.wallet_store.exists(name) {
            return Err(VulcanError::auth(
                "WALLET_NOT_FOUND",
                format!(
                    "Wallet '{}' from --wallet not found. Use `vulcan wallet list` for stored names.",
                    name
                ),
            ));
        }
        name.clone()
    } else {
        ctx.wallet_store
            .default_wallet()
            .map_err(|e| VulcanError::config("CONFIG_ERROR", e.to_string()))?
            .ok_or_else(|| {
                VulcanError::config(
                    "NO_DEFAULT_WALLET",
                    "No default wallet set. Use 'vulcan wallet set-default <NAME>' or pass --wallet <NAME>",
                )
            })?
    };

    let wallet_file = ctx
        .wallet_store
        .load(&wallet_name)
        .map_err(|e| VulcanError::auth("WALLET_NOT_FOUND", e.to_string()))?;

    let authority = Pubkey::from_str(&wallet_file.public_key)
        .map_err(|e| VulcanError::validation("INVALID_PUBKEY", e.to_string()))?;
    Ok((wallet_name, authority))
}

/// Resolve the active authority pubkey (no decryption needed).
pub(crate) fn resolve_authority(ctx: &AppContext) -> Result<Pubkey, VulcanError> {
    resolve_authority_name(ctx).map(|(_, authority)| authority)
}

pub(crate) async fn sdk_trader_for_isolated_builder(
    ctx: &AppContext,
    authority: Pubkey,
) -> Result<Trader, VulcanError> {
    let state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    Ok(state.to_sdk_trader_for_isolated_builder())
}

pub fn bracket_leg_orders(
    tp: Option<f64>,
    sl: Option<f64>,
) -> Option<phoenix_rise::core::BracketLegOrders> {
    if tp.is_none() && sl.is_none() {
        return None;
    }

    Some(phoenix_rise::core::BracketLegOrders {
        take_profit: tp.map(BracketLeg::new),
        stop_loss: sl.map(BracketLeg::new),
    })
}

/// Build a bracket where each leg is sized to an explicit base-lot amount.
/// The SDK rejects this on limit orders (`UnsupportedLimitBracketLegSizing`),
/// but market orders and `set_tpsl` need it so the on-chain `max_size`
/// matches the actual position and renders correctly in Phoenix UI.
pub fn sized_bracket_leg_orders(
    tp: Option<f64>,
    sl: Option<f64>,
    base_lots: u64,
) -> Option<BracketLegOrders> {
    if tp.is_none() && sl.is_none() {
        return None;
    }
    let leg = |price: f64| BracketLeg::new(price).with_size(BracketLegSize::BaseLots(base_lots));
    Some(BracketLegOrders {
        take_profit: tp.map(leg),
        stop_loss: sl.map(leg),
    })
}

/// Default compute-unit budget for a single Phoenix tx. Sized for a typical
/// place/cancel/position ix plus the activate-trader overhead.
pub const DEFAULT_CU_LIMIT: u32 = 400_000;

/// Solana's hard cap on per-tx requested compute units.
pub const MAX_CU_LIMIT: u32 = 1_400_000;

/// Build, optionally sign, and submit a transaction with the default CU budget.
pub async fn send_or_dry_run(
    ctx: &AppContext,
    ixs: Vec<solana_sdk::instruction::Instruction>,
    wallet: &ResolvedSigner,
) -> Result<Option<String>, VulcanError> {
    send_or_dry_run_with_cu_limit(ctx, ixs, wallet, DEFAULT_CU_LIMIT).await
}

/// Build, optionally sign, and submit a transaction with a caller-supplied CU
/// budget. Used by bundles that exceed the default (e.g. multi-leg
/// `place_limit_order_with_conditionals`, where each leg consumes ~145k CUs).
pub async fn send_or_dry_run_with_cu_limit(
    ctx: &AppContext,
    ixs: Vec<solana_sdk::instruction::Instruction>,
    wallet: &ResolvedSigner,
    cu_limit: u32,
) -> Result<Option<String>, VulcanError> {
    send_or_dry_run_with_options(ctx, ixs, wallet, cu_limit, None).await
}

/// Compute-budget instructions prepended to every Vulcan-compiled
/// transaction: the CU limit (capped at [`MAX_CU_LIMIT`]) and, when set, a
/// priority fee in micro-lamports per CU.
pub(crate) fn compute_budget_ixs(
    cu_limit: u32,
    cu_price_micro_lamports: Option<u64>,
) -> Vec<solana_sdk::instruction::Instruction> {
    use solana_compute_budget_interface::ComputeBudgetInstruction;
    let mut ixs = vec![ComputeBudgetInstruction::set_compute_unit_limit(
        cu_limit.min(MAX_CU_LIMIT),
    )];
    if let Some(price) = cu_price_micro_lamports.filter(|p| *p > 0) {
        ixs.push(ComputeBudgetInstruction::set_compute_unit_price(price));
    }
    ixs
}

/// [`send_or_dry_run_with_cu_limit`] with an optional priority fee.
pub async fn send_or_dry_run_with_options(
    ctx: &AppContext,
    ixs: Vec<solana_sdk::instruction::Instruction>,
    wallet: &ResolvedSigner,
    cu_limit: u32,
    cu_price_micro_lamports: Option<u64>,
) -> Result<Option<String>, VulcanError> {
    if ctx.dry_run {
        return Ok(None);
    }

    let rpc_client = ctx.rpc_client_async();

    let recent_blockhash = rpc_client
        .get_latest_blockhash()
        .await
        .map_err(|e| VulcanError::network("BLOCKHASH_FAILED", e.to_string()))?;

    let mut all_ixs = compute_budget_ixs(cu_limit, cu_price_micro_lamports);
    all_ixs.extend(ixs);

    let fee_payer = wallet.authority;
    let mut tx = solana_sdk::transaction::Transaction::new_with_payer(&all_ixs, Some(&fee_payer));
    tx.message.recent_blockhash = recent_blockhash;
    let vtx = solana_sdk::transaction::VersionedTransaction::from(tx);

    sign_and_submit(ctx, vtx, wallet).await
}

/// Sign a prebuilt (for example server-compiled v0 + lookup-table)
/// transaction verbatim and submit it, with the same signer checks and
/// `TX_STATUS_UNKNOWN` reconciliation as Vulcan-compiled transactions.
/// Callers must validate the message first (see
/// [`crate::commands::collateral::validate_prebuilt_transaction`]).
pub async fn send_prebuilt_or_dry_run(
    ctx: &AppContext,
    vtx: solana_sdk::transaction::VersionedTransaction,
    wallet: &ResolvedSigner,
) -> Result<Option<String>, VulcanError> {
    if ctx.dry_run {
        return Ok(None);
    }
    sign_and_submit(ctx, vtx, wallet).await
}

/// Sign `vtx` with the active wallet and submit it. A send error that does
/// not prove the outcome triggers one status check, so a landed transaction
/// is reported as landed and an unknown one surfaces as
/// [`TX_STATUS_UNKNOWN`] with its signature instead of being retried.
async fn sign_and_submit(
    ctx: &AppContext,
    mut vtx: solana_sdk::transaction::VersionedTransaction,
    wallet: &ResolvedSigner,
) -> Result<Option<String>, VulcanError> {
    let signer = wallet.transaction_signer()?;

    let fee_payer = signer.pubkey();
    if fee_payer != wallet.authority {
        return Err(VulcanError::auth(
            "SIGNER_PUBKEY_MISMATCH",
            format!(
                "Signer pubkey {} does not match active wallet authority {}",
                fee_payer, wallet.authority
            ),
        ));
    }
    if vtx.message.static_account_keys().first() != Some(&fee_payer) {
        return Err(VulcanError::auth(
            "SIGNER_PUBKEY_MISMATCH",
            "Transaction fee payer is not the active wallet authority",
        ));
    }

    let signed = signer
        .sign_transaction(&mut vtx)
        .await
        .map_err(|e| VulcanError::auth("TX_SIGN_FAILED", e.to_string()))?;

    if matches!(signed, SignTransactionResult::Partial(_)) {
        return Err(VulcanError::auth(
            "PARTIAL_SIGNATURE",
            "Transaction was only partially signed; Vulcan live transactions currently require one complete signer.",
        ));
    }

    let tx_sig = *vtx.signatures.first().ok_or_else(|| {
        VulcanError::internal(
            "TX_SIGNATURE_MISSING",
            "signed transaction has no signature",
        )
    })?;

    let rpc_client = ctx.rpc_client_async();
    let send_err = match rpc_client.send_and_confirm_transaction(&vtx).await {
        Ok(sig) => return Ok(Some(sig.to_string())),
        Err(err) => err,
    };

    if classify_send_error(&send_err) == SendErrorClass::Definitive {
        return Err(tx_send_failed(&tx_sig, &send_err.to_string()));
    }

    // The tx may have landed even though confirmation failed. Check once so a
    // landed order is reported as landed and an unknown one is never retried
    // blindly.
    let status = observe_signature_status(&rpc_client, &tx_sig, false).await;
    resolve_ambiguous_send(&tx_sig, &send_err.to_string(), status)
}

/// Look up one signature's status at `confirmed` commitment. With
/// `search_history`, signatures older than the RPC status cache are found too.
pub(crate) async fn observe_signature_status(
    rpc_client: &solana_rpc_client::nonblocking::rpc_client::RpcClient,
    tx_sig: &solana_sdk::signature::Signature,
    search_history: bool,
) -> ObservedSignatureStatus {
    let response = if search_history {
        rpc_client
            .get_signature_statuses_with_history(std::slice::from_ref(tx_sig))
            .await
    } else {
        rpc_client
            .get_signature_statuses(std::slice::from_ref(tx_sig))
            .await
    };
    match response {
        Ok(response) => match response.value.into_iter().next().flatten() {
            None => ObservedSignatureStatus::NotFound,
            Some(status)
                if !status.satisfies_commitment(
                    solana_commitment_config::CommitmentConfig::confirmed(),
                ) =>
            {
                ObservedSignatureStatus::Pending
            }
            Some(status) => match status.err {
                None => ObservedSignatureStatus::Landed,
                Some(err) => ObservedSignatureStatus::Failed(err.to_string()),
            },
        },
        Err(err) => ObservedSignatureStatus::Unavailable(err.to_string()),
    }
}

/// Whether a `send_and_confirm_transaction` error proves the tx did not land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendErrorClass {
    /// Preflight/simulation rejection, an RPC rejection of the send itself,
    /// or an on-chain transaction error: the outcome is known.
    Definitive,
    /// Transport, timeout, or confirmation failure: the tx may have landed.
    Ambiguous,
}

pub(crate) fn classify_send_error(
    err: &solana_rpc_client_api::client_error::Error,
) -> SendErrorClass {
    use solana_rpc_client_api::client_error::ErrorKind;
    use solana_rpc_client_api::request::{RpcError, RpcRequest};

    if err.kind.get_transaction_error().is_some() {
        return SendErrorClass::Definitive;
    }
    match err.kind.as_ref() {
        ErrorKind::RpcError(RpcError::RpcResponseError { .. })
            if matches!(err.request(), Some(RpcRequest::SendTransaction)) =>
        {
            SendErrorClass::Definitive
        }
        ErrorKind::SigningError(_) => SendErrorClass::Definitive,
        _ => SendErrorClass::Ambiguous,
    }
}

/// One post-failure `getSignatureStatuses` observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObservedSignatureStatus {
    NotFound,
    /// Seen, but below `confirmed` commitment.
    Pending,
    /// Confirmed with no error.
    Landed,
    /// Confirmed with a transaction error.
    Failed(String),
    /// The status query itself failed.
    Unavailable(String),
}

fn tx_send_failed(tx_sig: &solana_sdk::signature::Signature, detail: &str) -> VulcanError {
    VulcanError::tx_failed(
        "TX_SEND_FAILED",
        format!("transaction {tx_sig} failed: {detail}"),
    )
    .with_tx_signature(tx_sig)
}

pub(crate) fn resolve_ambiguous_send(
    tx_sig: &solana_sdk::signature::Signature,
    send_err: &str,
    status: ObservedSignatureStatus,
) -> Result<Option<String>, VulcanError> {
    let observed = match status {
        ObservedSignatureStatus::Landed => return Ok(Some(tx_sig.to_string())),
        ObservedSignatureStatus::Failed(tx_err) => {
            return Err(tx_send_failed(
                tx_sig,
                &format!("{tx_err} (after send error: {send_err})"),
            ))
        }
        ObservedSignatureStatus::NotFound => "not found".to_string(),
        ObservedSignatureStatus::Pending => "seen but not yet confirmed".to_string(),
        ObservedSignatureStatus::Unavailable(e) => format!("status check failed: {e}"),
    };
    Err(VulcanError::tx_failed(
        TX_STATUS_UNKNOWN,
        format!(
            "transaction {tx_sig} outcome unknown ({observed}) after send error: {send_err}. \
             Reconcile on-chain (check the signature, positions, and open orders) before retrying."
        ),
    )
    .with_tx_signature(tx_sig))
}

/// Error code for a submitted transaction whose outcome could not be
/// determined. The message carries the signature to reconcile.
pub const TX_STATUS_UNKNOWN: &str = "TX_STATUS_UNKNOWN";

/// Build a conditional-orders account init instruction when the PDA is missing
/// or exists as the zero-sized system account left behind by some isolated
/// subaccount flows.
pub(crate) async fn conditional_orders_init_ixs_if_needed(
    ctx: &AppContext,
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    authority: Pubkey,
    trader_pda: Pubkey,
) -> Result<Vec<solana_sdk::instruction::Instruction>, VulcanError> {
    let conditional_orders =
        phoenix_rise::ix::constants::get_conditional_orders_address(&trader_pda)
            .map_err(|e| VulcanError::api("CONDITIONAL_ORDERS_PDA_FAILED", e.to_string()))?;
    let rpc_client = ctx.rpc_client_async();
    let response = rpc_client
        .get_account_with_commitment(&conditional_orders, rpc_client.commitment())
        .await
        .map_err(|e| VulcanError::network("CONDITIONAL_ORDERS_FETCH_FAILED", e.to_string()))?;

    let needs_init = response
        .value
        .as_ref()
        .map(|account| account.data.is_empty())
        .unwrap_or(true);

    if !needs_init {
        return Ok(Vec::new());
    }

    builder
        .build_create_conditional_orders_account(
            authority,
            authority,
            trader_pda,
            DEFAULT_CONDITIONAL_ORDERS_CAPACITY,
        )
        .map_err(|e| VulcanError::api("BUILD_CONDITIONAL_ORDERS_INIT_FAILED", e.to_string()))
}

fn insert_before_first_order_or_conditional_ix(
    ixs: &mut Vec<solana_sdk::instruction::Instruction>,
    init_ixs: Vec<solana_sdk::instruction::Instruction>,
) {
    if init_ixs.is_empty() {
        return;
    }

    let insert_at = ixs
        .iter()
        .position(is_order_or_position_conditional_ix)
        .unwrap_or(ixs.len());
    ixs.splice(insert_at..insert_at, init_ixs);
}

fn is_order_or_position_conditional_ix(ix: &solana_sdk::instruction::Instruction) -> bool {
    ix.program_id == *phoenix_rise::ix::PHOENIX_PROGRAM_ID
        && (ix
            .data
            .starts_with(&phoenix_rise::ix::PhoenixInstruction::PlaceMarketOrder.discriminant())
            || ix
                .data
                .starts_with(&phoenix_rise::ix::PhoenixInstruction::PlaceLimitOrder.discriminant())
            || ix.data.starts_with(
                &phoenix_rise::ix::PhoenixInstruction::PlaceLimitOrderWithConditionals
                    .discriminant(),
            )
            || ix.data.starts_with(
                &phoenix_rise::ix::PhoenixInstruction::PlacePositionConditionalOrder.discriminant(),
            ))
}

// ── TP/SL level input ───────────────────────────────────────────────────

/// How a caller wants to size a single TP or SL leg.
#[derive(Debug, Clone, Copy)]
pub enum TpSlSize {
    /// Cover the full current position. Only valid when this is the only level
    /// on a given side — multi-level requires explicit per-leg sizes.
    Full,
    /// Explicit base lots.
    Lots(u64),
    /// Tokens of the base asset (e.g., 0.5 SOL). Resolved against the market's
    /// `base_lots_decimals`.
    Tokens(f64),
}

/// User-facing TP or SL leg before resolution against the live position.
#[derive(Debug, Clone, Copy)]
pub struct TpSlInput {
    pub price: f64,
    pub size: TpSlSize,
}

impl TpSlInput {
    pub fn full(price: f64) -> Self {
        Self {
            price,
            size: TpSlSize::Full,
        }
    }
}

/// Parse CLI inputs for one side of TP or SL into a single `Vec<TpSlInput>`.
///
/// Accepts either the legacy single-price flag (`--tp`/`--sl`) or the
/// repeatable level flag (`--tp-level`/`--sl-level`) with `PRICE[:SIZE]`
/// entries. The two forms are mutually exclusive.
pub fn parse_cli_tpsl_levels(
    single_flag: &str,
    level_flag: &str,
    single: Option<f64>,
    levels: &[String],
) -> Result<Vec<TpSlInput>, VulcanError> {
    if single.is_some() && !levels.is_empty() {
        return Err(VulcanError::validation(
            "TPSL_FLAG_CONFLICT",
            format!("{} and {} cannot be combined", single_flag, level_flag),
        ));
    }
    if let Some(price) = single {
        return Ok(vec![TpSlInput::full(price)]);
    }
    levels
        .iter()
        .map(|s| parse_tpsl_level_str(s, level_flag))
        .collect()
}

fn parse_tpsl_level_str(s: &str, flag: &str) -> Result<TpSlInput, VulcanError> {
    let mut parts = s.splitn(2, ':');
    let price_str = parts.next().unwrap_or("");
    let price: f64 = price_str.trim().parse().map_err(|_| {
        VulcanError::validation(
            "TPSL_LEVEL_PARSE",
            format!("{} expects PRICE[:SIZE_TOKENS], got '{}'", flag, s),
        )
    })?;
    let size = match parts.next() {
        None => TpSlSize::Full,
        Some(sz) => {
            let tokens: f64 = sz.trim().parse().map_err(|_| {
                VulcanError::validation(
                    "TPSL_LEVEL_PARSE",
                    format!("{} expects PRICE[:SIZE_TOKENS], got '{}'", flag, s),
                )
            })?;
            TpSlSize::Tokens(tokens)
        }
    };
    Ok(TpSlInput { price, size })
}

// ── Size resolution ─────────────────────────────────────────────────────

/// Caller-supplied way to express order size.
#[derive(Debug, Clone, Copy)]
pub enum SizeSpec {
    /// Already in base lots — no conversion.
    Lots(f64),
    /// Tokens of the base asset (e.g., 1.18 SOL).
    Tokens(f64),
    /// USDC notional. Quoted against current mid; actual fill differs by spread + impact.
    Notional(f64),
}

#[derive(Debug, Clone, Copy)]
pub struct ResolvedSize {
    pub base_lots: f64,
    pub quoted_mark: Option<f64>,
}

/// Pick exactly one of the three size sources, mapping to a SizeSpec.
/// Returns `validation` errors for ambiguous or missing input.
pub fn size_spec_from_inputs(
    size: Option<f64>,
    tokens: Option<f64>,
    notional_usdc: Option<f64>,
) -> Result<SizeSpec, VulcanError> {
    let count = size.is_some() as u8 + tokens.is_some() as u8 + notional_usdc.is_some() as u8;
    if count == 0 {
        return Err(VulcanError::validation(
            "MISSING_SIZE",
            "One of `size`, `tokens`, or `notional_usdc` is required.",
        ));
    }
    if count > 1 {
        return Err(VulcanError::validation(
            "AMBIGUOUS_SIZE",
            "Provide only one of `size`, `tokens`, or `notional_usdc`.",
        ));
    }
    if let Some(n) = size {
        return Ok(SizeSpec::Lots(n));
    }
    if let Some(n) = tokens {
        return Ok(SizeSpec::Tokens(n));
    }
    Ok(SizeSpec::Notional(notional_usdc.unwrap()))
}

/// Resolve a SizeSpec into base lots, fetching market metadata and a quote
/// price as needed. Adds zero round trips for `Lots`, one (cached) metadata
/// read for `Tokens`, and metadata + a mid-price snapshot fetched in parallel
/// for `Notional`.
pub async fn resolve_base_lots(
    ctx: &AppContext,
    symbol: &str,
    spec: SizeSpec,
) -> Result<ResolvedSize, VulcanError> {
    match spec {
        SizeSpec::Lots(n) => Ok(ResolvedSize {
            base_lots: n,
            quoted_mark: None,
        }),
        SizeSpec::Tokens(n) => {
            let lots = tokens_to_base_lots(ctx, symbol, n).await?;
            Ok(ResolvedSize {
                base_lots: lots,
                quoted_mark: None,
            })
        }
        SizeSpec::Notional(notional) => {
            if notional <= 0.0 {
                return Err(VulcanError::validation(
                    "SIZE_TOO_SMALL",
                    "notional_usdc must be positive.",
                ));
            }
            let (mark_result, metadata_result) = tokio::join!(
                crate::commands::market::fetch_market_quote_price(ctx, symbol),
                ctx.metadata(),
            );
            let mark = mark_result?;
            let metadata = metadata_result?;
            if mark <= 0.0 {
                return Err(VulcanError::api(
                    "INVALID_MARK_PRICE",
                    format!("Mid price for {} is non-positive: {}", symbol, mark),
                ));
            }
            let calc = crate::commands::sizing::market_calculator(metadata, symbol)?;
            let lots = crate::commands::sizing::notional_to_base_lots(calc, notional, mark)?;
            Ok(ResolvedSize {
                base_lots: lots as f64,
                quoted_mark: Some(mark),
            })
        }
    }
}

/// Resolve a SizeSpec into base lots using the supplied limit price for the
/// `Notional` branch. Unlike `resolve_base_lots`, this never fetches a mark
/// price — the caller's limit price is authoritative for the limit order it is
/// about to place, which is also the price the user expects their notional to
/// be denominated against.
pub async fn resolve_base_lots_with_limit_price(
    ctx: &AppContext,
    symbol: &str,
    spec: SizeSpec,
    limit_price: f64,
) -> Result<ResolvedSize, VulcanError> {
    match spec {
        SizeSpec::Lots(n) => Ok(ResolvedSize {
            base_lots: n,
            quoted_mark: None,
        }),
        SizeSpec::Tokens(n) => {
            let lots = tokens_to_base_lots(ctx, symbol, n).await?;
            Ok(ResolvedSize {
                base_lots: lots,
                quoted_mark: None,
            })
        }
        SizeSpec::Notional(notional) => {
            if notional <= 0.0 {
                return Err(VulcanError::validation(
                    "SIZE_TOO_SMALL",
                    "notional_usdc must be positive.",
                ));
            }
            if limit_price <= 0.0 {
                return Err(VulcanError::validation(
                    "INVALID_PRICE",
                    "limit price must be positive.",
                ));
            }
            let metadata = ctx.metadata().await?;
            let calc = crate::commands::sizing::market_calculator(metadata, symbol)?;
            let lots = crate::commands::sizing::notional_to_base_lots(calc, notional, limit_price)?;
            Ok(ResolvedSize {
                base_lots: lots as f64,
                quoted_mark: Some(limit_price),
            })
        }
    }
}

async fn tokens_to_base_lots(
    ctx: &AppContext,
    symbol: &str,
    tokens: f64,
) -> Result<f64, VulcanError> {
    let metadata = ctx.metadata().await?;
    let calc = crate::commands::sizing::market_calculator(metadata, symbol)?;
    Ok(crate::commands::sizing::tokens_to_base_lots(calc, tokens)? as f64)
}

// ── Execution ───────────────────────────────────────────────────────────

pub async fn execute(ctx: &AppContext, cmd: TradeCommand) -> Result<(), VulcanError> {
    match cmd {
        TradeCommand::MarketBuy {
            symbol,
            size,
            tokens,
            notional_usdc,
            tp,
            sl,
            isolated,
            collateral,
            collateral_asset,
            reduce_only,
            slippage_bps,
        } => {
            let spec = size_spec_from_inputs(size, tokens, notional_usdc)?;
            execute_market_order(
                ctx,
                &symbol,
                spec,
                Side::Bid,
                tp,
                sl,
                isolated,
                collateral,
                collateral_asset.as_deref(),
                reduce_only,
                slippage_bps,
            )
            .await
        }
        TradeCommand::MarketSell {
            symbol,
            size,
            tokens,
            notional_usdc,
            tp,
            sl,
            isolated,
            collateral,
            collateral_asset,
            reduce_only,
            slippage_bps,
        } => {
            let spec = size_spec_from_inputs(size, tokens, notional_usdc)?;
            execute_market_order(
                ctx,
                &symbol,
                spec,
                Side::Ask,
                tp,
                sl,
                isolated,
                collateral,
                collateral_asset.as_deref(),
                reduce_only,
                slippage_bps,
            )
            .await
        }
        TradeCommand::LimitBuy {
            symbol,
            size,
            price,
            tp,
            sl,
            isolated,
            collateral,
            collateral_asset,
            subaccount_index,
            reduce_only,
        } => {
            execute_limit_order(
                ctx,
                &symbol,
                size,
                price,
                Side::Bid,
                tp,
                sl,
                isolated,
                collateral,
                collateral_asset.as_deref(),
                subaccount_index,
                reduce_only,
            )
            .await
        }
        TradeCommand::LimitSell {
            symbol,
            size,
            price,
            tp,
            sl,
            isolated,
            collateral,
            collateral_asset,
            subaccount_index,
            reduce_only,
        } => {
            execute_limit_order(
                ctx,
                &symbol,
                size,
                price,
                Side::Ask,
                tp,
                sl,
                isolated,
                collateral,
                collateral_asset.as_deref(),
                subaccount_index,
                reduce_only,
            )
            .await
        }
        TradeCommand::Cancel { symbol, order_ids } => execute_cancel(ctx, &symbol, order_ids).await,
        TradeCommand::CancelAll { symbol } => match symbol {
            Some(s) => execute_cancel_all(ctx, &s).await,
            None => execute_cancel_all_markets(ctx).await,
        },
        TradeCommand::Orders { symbol } => execute_orders(ctx, symbol.as_deref()).await,
        TradeCommand::SetTpsl {
            symbol,
            tp,
            sl,
            tp_levels,
            sl_levels,
        } => {
            let tp_inputs = parse_cli_tpsl_levels("--tp", "--tp-level", tp, &tp_levels)?;
            let sl_inputs = parse_cli_tpsl_levels("--sl", "--sl-level", sl, &sl_levels)?;
            execute_set_tpsl(ctx, &symbol, tp_inputs, sl_inputs).await
        }
        TradeCommand::CancelTpsl { symbol, tp, sl } => {
            execute_cancel_tpsl(ctx, &symbol, tp, sl).await
        }
    }
}

fn order_flags(reduce_only: bool) -> OrderFlags {
    if reduce_only {
        OrderFlags::ReduceOnly
    } else {
        OrderFlags::None
    }
}

type Ix = solana_sdk::instruction::Instruction;
type AsyncRpc = solana_rpc_client::nonblocking::rpc_client::RpcClient;

/// Bracket ticket that never checks the conditional-orders account itself.
/// Callers prepend `conditional_orders_init_ixs_if_needed`, which also handles
/// the zero-sized system account some isolated flows leave behind.
fn bracket_ticket(
    rpc_client: Arc<AsyncRpc>,
    bracket: BracketLegOrders,
) -> phoenix_rise::core::BracketLegTicket {
    phoenix_rise::core::BracketLegTicket::new(rpc_client, bracket)
        .without_conditional_orders_account_check()
}

/// Market-order ticket builder for the trader account `trader_account`, with
/// the reduce-only flag set when requested.
pub(crate) fn market_order_ticket(
    authority: Pubkey,
    trader_account: Pubkey,
    symbol: &str,
    side: Side,
    num_base_lots: u64,
    reduce_only: bool,
) -> phoenix_rise::core::MarketOrderTicketBuilder {
    phoenix_rise::core::MarketOrderTicket::builder()
        .authority(authority)
        .trader_account(trader_account)
        .symbol(symbol)
        .side(side)
        .num_base_lots(num_base_lots)
        .order_flags(order_flags(reduce_only))
}

/// Params for `PhoenixTxBuilder::build_isolated_market_order_with_params`,
/// with the reduce-only flag and the slippage-bounded limit price that the
/// convenience method cannot set.
fn isolated_market_order_params(
    side: Side,
    num_base_lots: u64,
    price_in_ticks: Option<u64>,
    collateral: Option<IsolatedCollateralFlow>,
    reduce_only: bool,
) -> phoenix_rise::ix::market_order::IsolatedMarketOrderParams {
    phoenix_rise::ix::market_order::IsolatedMarketOrderParams {
        side,
        price_in_ticks,
        num_base_lots,
        num_quote_lots: None,
        min_base_lots_to_fill: 0,
        min_quote_lots_to_fill: 0,
        self_trade_behavior: phoenix_rise::ix::types::SelfTradeBehavior::Abort,
        match_limit: None,
        client_order_id: 0,
        last_valid_slot: None,
        order_flags: order_flags(reduce_only),
        cancel_existing: false,
        allow_cross_and_isolated: true,
        collateral,
        target_leverage_bps: None,
    }
}

/// `--collateral` for isolated orders: the USDC the isolated subaccount should
/// hold before the order. Only the shortfall moves from cross margin, so a
/// subaccount already holding enough receives nothing. Market and limit
/// orders, with or without `--subaccount-index`, share this meaning.
fn isolated_collateral_flow(
    collateral_usdc: Option<f64>,
) -> Result<Option<IsolatedCollateralFlow>, VulcanError> {
    collateral_usdc
        .map(|c| {
            crate::commands::sizing::usdc_to_quote_lots(c)
                .map(|lots| IsolatedCollateralFlow::TransferFromCrossMargin { collateral: lots })
        })
        .transpose()
}

/// Isolated funding from `--collateral` and `--collateral-asset`. USDC (the
/// default) keeps the target-level meaning of [`isolated_collateral_flow`];
/// a spot asset moves exactly `collateral` units of it from cross margin.
async fn resolve_isolated_collateral_flow(
    ctx: &AppContext,
    collateral: Option<f64>,
    collateral_asset: Option<&str>,
) -> Result<Option<IsolatedCollateralFlow>, VulcanError> {
    let asset = match collateral_asset {
        None => return isolated_collateral_flow(collateral),
        Some(symbol) => crate::commands::margin::resolve_asset(ctx, symbol).await?,
    };
    if asset.is_usdc() {
        return isolated_collateral_flow(collateral);
    }
    let amount = collateral.ok_or_else(|| {
        VulcanError::validation(
            "INVALID_COLLATERAL",
            "--collateral-asset needs --collateral <AMOUNT>",
        )
    })?;
    crate::commands::collateral::spot_isolated_collateral_flow(&asset, amount).map(Some)
}

/// Whole base lots from a caller-supplied lot count.
fn whole_base_lots(size: f64) -> Result<u64, VulcanError> {
    if !size.is_finite() || size < 1.0 {
        return Err(VulcanError::validation(
            "SIZE_TOO_SMALL",
            format!("size must be at least 1 base lot, got {size}"),
        ));
    }
    Ok(size.floor() as u64)
}

/// Slippage bound for a market order on `symbol`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SlippageBound {
    pub slippage_bps: u32,
    /// Worst acceptable fill price in USD.
    pub limit_price: f64,
    pub limit_ticks: u64,
}

/// Slippage bound from the current mid (falling back to mark), using
/// `slippage_bps` or the configured default.
pub(crate) async fn market_slippage_bound(
    ctx: &AppContext,
    symbol: &str,
    side: Side,
    slippage_bps: Option<u32>,
) -> Result<SlippageBound, VulcanError> {
    let slippage_bps = slippage_bps.unwrap_or(ctx.config.trading.default_slippage_bps);
    let (reference, metadata) = tokio::join!(
        crate::commands::market::fetch_market_quote_price(ctx, symbol),
        ctx.metadata(),
    );
    let reference_price = reference?;
    let calc = crate::commands::sizing::market_calculator(metadata?, symbol)?;
    slippage_bound(calc, reference_price, side, slippage_bps)
}

pub(crate) fn slippage_bound(
    calc: &phoenix_rise::math::MarketCalculator,
    reference_price: f64,
    side: Side,
    slippage_bps: u32,
) -> Result<SlippageBound, VulcanError> {
    let limit_price =
        crate::commands::sizing::slippage_limit_price(reference_price, side, slippage_bps)?;
    let limit_ticks =
        crate::commands::sizing::slippage_limit_ticks(calc, reference_price, side, slippage_bps)?;
    Ok(SlippageBound {
        slippage_bps,
        limit_price,
        limit_ticks: limit_ticks.as_inner(),
    })
}

/// Cross-margin market order, optionally with conditional-order TP/SL legs.
/// The bound's limit price caps the fill.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cross_market_order_ixs(
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    rpc_client: Arc<AsyncRpc>,
    authority: Pubkey,
    trader_pda: Pubkey,
    subaccount_index: u8,
    symbol: &str,
    side: Side,
    num_base_lots: u64,
    reduce_only: bool,
    limit_price: Option<f64>,
    bracket: Option<BracketLegOrders>,
) -> Result<Vec<Ix>, VulcanError> {
    let mut ticket_builder = market_order_ticket(
        authority,
        trader_pda,
        symbol,
        side,
        num_base_lots,
        reduce_only,
    );
    if subaccount_index != 0 {
        ticket_builder = ticket_builder.subaccount_index(subaccount_index);
    }
    if let Some(limit_price) = limit_price {
        ticket_builder = ticket_builder.price(limit_price);
    }
    if let Some(bracket) = bracket {
        ticket_builder = ticket_builder.bracket_leg_ticket(bracket_ticket(rpc_client, bracket));
    }
    let ticket = ticket_builder
        .build()
        .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
    builder
        .place_market_order(ticket)
        .await
        .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_market_order_inner(
    ctx: &AppContext,
    symbol: &str,
    size: f64,
    side: Side,
    tp: Option<f64>,
    sl: Option<f64>,
    isolated: bool,
    collateral: Option<f64>,
    collateral_asset: Option<&str>,
    reduce_only: bool,
    slippage_bps: Option<u32>,
) -> Result<OrderResult, VulcanError> {
    let num_base_lots = whole_base_lots(size)?;
    let collateral_flow =
        resolve_isolated_collateral_flow(ctx, collateral, collateral_asset).await?;
    let (wallet, authority, trader_pda) = resolve_wallet_and_pda(ctx, None).await?;
    let bound = market_slippage_bound(ctx, symbol, side, slippage_bps).await?;
    let builder = ctx.tx_builder().await?;

    // Pin bracket size to the order's base lots so the resulting conditional
    // orders carry an explicit max_size. The SDK default (size_percent: 100)
    // stores max_size = 0, which Phoenix UI renders as "size 0".
    let bracket = sized_bracket_leg_orders(tp, sl, num_base_lots);

    let ixs = if isolated {
        let trader = sdk_trader_for_isolated_builder(ctx, authority).await?;
        let conditional_init_target = trader
            .get_or_create_isolated_subaccount_key(symbol)
            .and_then(|sub_key| {
                let creates_subaccount = !trader.subaccount_exists(sub_key.subaccount_index);
                (creates_subaccount || bracket.is_some()).then(|| sub_key.pda())
            });

        let mut ixs = builder
            .build_isolated_market_order_with_params(
                &trader,
                symbol,
                isolated_market_order_params(
                    side,
                    num_base_lots,
                    Some(bound.limit_ticks),
                    collateral_flow,
                    reduce_only,
                ),
                bracket.as_ref(),
            )
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;

        if let Some(trader_pda) = conditional_init_target {
            let init_ixs =
                conditional_orders_init_ixs_if_needed(ctx, &builder, authority, trader_pda).await?;
            insert_before_first_order_or_conditional_ix(&mut ixs, init_ixs);
        }

        ixs
    } else {
        reject_isolated_only(ctx, symbol).await?;
        let mut ixs = cross_market_order_ixs(
            &builder,
            ctx.rpc_client_async(),
            authority,
            trader_pda,
            0,
            symbol,
            side,
            num_base_lots,
            reduce_only,
            Some(bound.limit_price),
            bracket.clone(),
        )
        .await?;
        if bracket.is_some() {
            let init_ixs =
                conditional_orders_init_ixs_if_needed(ctx, &builder, authority, trader_pda).await?;
            insert_before_first_order_or_conditional_ix(&mut ixs, init_ixs);
        }
        ixs
    };

    let num_ixs = ixs.len();
    let sig = send_or_dry_run(ctx, ixs, &wallet).await?;

    let side_str = match side {
        Side::Bid => "buy",
        Side::Ask => "sell",
    };

    Ok(OrderResult {
        action: format!("market-{}", side_str),
        symbol: symbol.to_string(),
        side: side_str.to_string(),
        size: num_base_lots as f64,
        price: None,
        subaccount_index: None,
        tp,
        sl,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        quoted_mark: None,
        slippage_bps: Some(bound.slippage_bps),
        worst_price: Some(bound.limit_price),
    })
}

async fn reject_isolated_only(ctx: &AppContext, symbol: &str) -> Result<(), VulcanError> {
    if ctx.metadata().await?.is_isolated_only(symbol) {
        return Err(VulcanError::validation(
            "ISOLATED_ONLY_MARKET",
            format!(
                "{} is isolated-only. Use --isolated --collateral <AMOUNT>.",
                symbol
            ),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_market_order(
    ctx: &AppContext,
    symbol: &str,
    spec: SizeSpec,
    side: Side,
    tp: Option<f64>,
    sl: Option<f64>,
    isolated: bool,
    collateral: Option<f64>,
    collateral_asset: Option<&str>,
    reduce_only: bool,
    slippage_bps: Option<u32>,
) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm trade, or --dry-run to simulate",
        ));
    }

    let resolved = resolve_base_lots(ctx, symbol, spec).await?;

    let mut result = execute_market_order_inner(
        ctx,
        symbol,
        resolved.base_lots,
        side,
        tp,
        sl,
        isolated,
        collateral,
        collateral_asset,
        reduce_only,
        slippage_bps,
    )
    .await?;
    result.quoted_mark = resolved.quoted_mark;

    let side_str = &result.side;
    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({
            "command": format!("trade market-{}", side_str),
            "symbol": symbol,
            "dry_run": ctx.dry_run,
        }),
    );
    Ok(())
}

/// What an isolated limit order needs besides the trader and market.
#[derive(Debug, Clone)]
pub(crate) struct IsolatedLimitRequest {
    pub side: Side,
    pub price: f64,
    pub num_base_lots: u64,
    pub reduce_only: bool,
    pub collateral: Option<IsolatedCollateralFlow>,
    /// Explicit isolated subaccount; `None` lets the SDK pick one.
    pub subaccount_index: Option<u8>,
    pub bracket: Option<BracketLegOrders>,
}

/// Build an isolated limit order. Returns the subaccount it targets and its
/// instructions: subaccount registration, collateral top-up, the order (with
/// TP/SL as attached conditional orders), and the SDK's child-to-parent sweep.
/// Makes no network calls.
pub(crate) async fn isolated_limit_order_ixs(
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    metadata: &phoenix_rise::api::PhoenixMetadata,
    rpc_client: Arc<AsyncRpc>,
    trader: &Trader,
    symbol: &str,
    request: IsolatedLimitRequest,
) -> Result<(TraderKey, Vec<Ix>), VulcanError> {
    let calc = crate::commands::sizing::market_calculator(metadata, symbol)?;
    let price_in_ticks = calc
        .order_price_to_ticks(request.price, request.side)
        .map_err(|e| VulcanError::validation("INVALID_PRICE", e.to_string()))?
        .as_inner();
    let params = phoenix_rise::ix::limit_order::IsolatedLimitOrderParams {
        side: request.side,
        price_in_ticks,
        num_base_lots: request.num_base_lots,
        self_trade_behavior: phoenix_rise::ix::types::SelfTradeBehavior::Abort,
        match_limit: None,
        client_order_id: 0,
        last_valid_slot: None,
        order_flags: order_flags(request.reduce_only),
        cancel_existing: false,
        allow_cross_and_isolated: true,
        collateral: request.collateral.clone(),
        target_leverage_bps: None,
    };

    let auto_key = trader.get_or_create_isolated_subaccount_key(symbol);
    let sub_key = match request.subaccount_index {
        Some(0) => {
            return Err(VulcanError::validation(
                "INVALID_SUBACCOUNT_INDEX",
                "--subaccount-index must be greater than 0 for isolated orders.",
            ))
        }
        Some(index) => trader.subaccount_key(index),
        None => auto_key.clone().ok_or_else(|| {
            VulcanError::validation(
                "NO_AVAILABLE_SUBACCOUNT",
                "All isolated subaccount slots are in use.",
            )
        })?,
    };

    let mut ixs = if auto_key.as_ref().map(|k| k.subaccount_index) == Some(sub_key.subaccount_index)
    {
        builder
            .build_isolated_limit_order_with_params(trader, symbol, params)
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?
    } else {
        explicit_subaccount_limit_ixs(
            builder, metadata, trader, symbol, &sub_key, &request, params,
        )?
    };

    if let Some(bracket) = request.bracket {
        let ticket_builder = phoenix_rise::core::LimitOrderTicket::builder()
            .authority(sub_key.authority())
            .trader_account(sub_key.pda())
            .symbol(symbol)
            .side(request.side)
            .price(request.price)
            .num_base_lots(request.num_base_lots)
            .subaccount_index(sub_key.subaccount_index)
            .order_flags(order_flags(request.reduce_only))
            .self_trade_behavior(phoenix_rise::ix::types::SelfTradeBehavior::Abort)
            .bracket_leg_ticket(bracket_ticket(rpc_client, bracket));
        let ticket = ticket_builder
            .build()
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
        let with_conditionals = builder
            .place_limit_order(ticket)
            .await
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
        replace_limit_order_ix(&mut ixs, with_conditionals)?;
    }

    Ok((sub_key, ixs))
}

/// The SDK's isolated limit-order flow for a caller-chosen subaccount, which
/// `build_isolated_limit_order_with_params` cannot target: register and sync
/// the subaccount if missing, top its USDC up to the requested collateral,
/// place the order, then sweep idle collateral back to the parent.
fn explicit_subaccount_limit_ixs(
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    metadata: &phoenix_rise::api::PhoenixMetadata,
    trader: &Trader,
    symbol: &str,
    sub_key: &TraderKey,
    request: &IsolatedLimitRequest,
    params: phoenix_rise::ix::limit_order::IsolatedLimitOrderParams,
) -> Result<Vec<Ix>, VulcanError> {
    let authority = sub_key.authority();
    let parent_pda = trader.key.pda();
    let exists = trader.subaccount_exists(sub_key.subaccount_index);
    let mut ixs = Vec::new();

    if let Some(subaccount) = trader.subaccount(sub_key.subaccount_index) {
        if let Some(other) = subaccount
            .positions
            .keys()
            .find(|s| !s.eq_ignore_ascii_case(symbol))
        {
            return Err(VulcanError::validation(
                "SUBACCOUNT_IN_USE",
                format!(
                    "Isolated subaccount {} already holds a {} position.",
                    sub_key.subaccount_index, other
                ),
            ));
        }
    }

    if !exists {
        if !trader.subaccount_exists(0) {
            return Err(VulcanError::validation(
                "MISSING_CROSS_SUBACCOUNT",
                "Register the cross-margin trader account before creating isolated subaccounts.",
            ));
        }
        ixs.extend(
            builder
                .build_register_trader(authority, sub_key.pda_index, sub_key.subaccount_index)
                .map_err(|e| VulcanError::api("BUILD_REGISTER_FAILED", e.to_string()))?,
        );
        ixs.extend(
            builder
                .build_sync_parent_to_child(authority, parent_pda, sub_key.pda())
                .map_err(|e| VulcanError::api("BUILD_SYNC_FAILED", e.to_string()))?,
        );
    }

    if let Some(IsolatedCollateralFlow::TransferFromCrossMargin { collateral }) =
        &request.collateral
    {
        let child = trader
            .get_collateral_for_subaccount(sub_key.subaccount_index)
            .as_inner();
        let shortfall = crate::commands::sizing::isolated_collateral_shortfall(*collateral, child);
        if shortfall > 0 {
            let parent = trader
                .primary_subaccount()
                .map(|s| s.collateral.as_inner().max(0) as u64)
                .unwrap_or(0);
            if parent < shortfall {
                return Err(VulcanError::validation(
                    "INSUFFICIENT_PARENT_COLLATERAL",
                    format!(
                        "Isolated top-up needs {shortfall} quote lots but cross margin holds {parent}."
                    ),
                ));
            }
            ixs.push(
                phoenix_rise::ix::prelude::create_realloc_trader_ix(
                    authority,
                    authority,
                    sub_key.pda(),
                )
                .into(),
            );
            ixs.push(transfer_collateral_lots_ix(
                metadata,
                authority,
                parent_pda,
                sub_key.pda(),
                shortfall,
            )?);
        }
    }
    if let Some(IsolatedCollateralFlow::TransferSpotFromCrossMargin { token, amount }) =
        &request.collateral
    {
        ixs.extend(
            builder
                .build_transfer_spot_collateral(
                    authority,
                    parent_pda,
                    sub_key.pda(),
                    *token,
                    *amount,
                )
                .map_err(|e| VulcanError::api("BUILD_TRANSFER_FAILED", e.to_string()))?,
        );
    }

    let ticket = phoenix_rise::core::LimitOrderTicket::builder()
        .authority(authority)
        .trader_account(sub_key.pda())
        .symbol(symbol)
        .side(params.side)
        .price(request.price)
        .num_base_lots(params.num_base_lots)
        .subaccount_index(sub_key.subaccount_index)
        .order_flags(params.order_flags)
        .self_trade_behavior(params.self_trade_behavior)
        .build()
        .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
    let order_params = ticket
        .to_params(
            builder
                .order_ticket_metadata(symbol)
                .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?,
        )
        .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
    ixs.push(
        phoenix_rise::ix::limit_order::create_place_limit_order_ix(order_params)
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?
            .into(),
    );

    if exists {
        ixs.extend(
            builder
                .build_transfer_collateral_child_to_parent(authority, sub_key.pda(), parent_pda)
                .map_err(|e| VulcanError::api("BUILD_SWEEP_FAILED", e.to_string()))?,
        );
    }
    Ok(ixs)
}

/// A `transfer_collateral` instruction for an exact quote-lot amount.
fn transfer_collateral_lots_ix(
    metadata: &phoenix_rise::api::PhoenixMetadata,
    authority: Pubkey,
    src_trader_pda: Pubkey,
    dst_trader_pda: Pubkey,
    quote_lots: u64,
) -> Result<Ix, VulcanError> {
    let keys = metadata.keys();
    let parse = |s: &str| {
        Pubkey::from_str(s).map_err(|e| VulcanError::api("BUILD_TRANSFER_FAILED", e.to_string()))
    };
    let parse_all = |v: &[String]| v.iter().map(|s| parse(s)).collect::<Result<Vec<_>, _>>();
    let params = phoenix_rise::ix::prelude::TransferCollateralParams::builder()
        .trader(authority)
        .src_trader_account(src_trader_pda)
        .dst_trader_account(dst_trader_pda)
        .perp_asset_map(parse(&keys.perp_asset_map)?)
        .global_trader_index(parse_all(&keys.global_trader_index)?)
        .active_trader_buffer(parse_all(&keys.active_trader_buffer)?)
        .amount(quote_lots)
        .build()
        .map_err(|e| VulcanError::api("BUILD_TRANSFER_FAILED", e.to_string()))?;
    Ok(
        phoenix_rise::ix::prelude::create_transfer_collateral_ix(params)
            .map_err(|e| VulcanError::api("BUILD_TRANSFER_FAILED", e.to_string()))?
            .into(),
    )
}

fn has_discriminant(ix: &Ix, instruction: phoenix_rise::ix::PhoenixInstruction) -> bool {
    ix.program_id == *phoenix_rise::ix::PHOENIX_PROGRAM_ID
        && ix.data.starts_with(&instruction.discriminant())
}

/// Swap the single plain `place_limit_order` in `ixs` for `replacement`
/// (a `place_limit_order_with_conditionals`), keeping every other step.
fn replace_limit_order_ix(ixs: &mut Vec<Ix>, replacement: Vec<Ix>) -> Result<(), VulcanError> {
    let positions: Vec<usize> = ixs
        .iter()
        .enumerate()
        .filter(|(_, ix)| {
            has_discriminant(ix, phoenix_rise::ix::PhoenixInstruction::PlaceLimitOrder)
        })
        .map(|(i, _)| i)
        .collect();
    let [at] = positions.as_slice() else {
        return Err(VulcanError::internal(
            "BUILD_ORDER_FAILED",
            format!(
                "expected one limit-order instruction to attach TP/SL to, found {}",
                positions.len()
            ),
        ));
    };
    let at = *at;
    ixs.splice(at..=at, replacement);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_limit_order_inner(
    ctx: &AppContext,
    symbol: &str,
    size: f64,
    price: f64,
    side: Side,
    tp: Option<f64>,
    sl: Option<f64>,
    isolated: bool,
    collateral: Option<f64>,
    collateral_asset: Option<&str>,
    subaccount_index: Option<u8>,
    reduce_only: bool,
) -> Result<OrderResult, VulcanError> {
    let num_base_lots = whole_base_lots(size)?;
    let (wallet, authority, trader_pda) = resolve_wallet_and_pda(ctx, None).await?;
    let builder = ctx.tx_builder().await?;
    let bracket = bracket_leg_orders(tp, sl);

    let (ixs, placed_subaccount) = if isolated {
        let trader = sdk_trader_for_isolated_builder(ctx, authority).await?;
        let metadata = ctx.metadata().await?;
        let (sub_key, mut ixs) = isolated_limit_order_ixs(
            &builder,
            metadata,
            ctx.rpc_client_async(),
            &trader,
            symbol,
            IsolatedLimitRequest {
                side,
                price,
                num_base_lots,
                reduce_only,
                collateral: resolve_isolated_collateral_flow(ctx, collateral, collateral_asset)
                    .await?,
                subaccount_index,
                bracket: bracket.clone(),
            },
        )
        .await?;

        if bracket.is_some() || !trader.subaccount_exists(sub_key.subaccount_index) {
            let init_ixs =
                conditional_orders_init_ixs_if_needed(ctx, &builder, authority, sub_key.pda())
                    .await?;
            insert_before_first_order_or_conditional_ix(&mut ixs, init_ixs);
        }
        (ixs, Some(sub_key.subaccount_index))
    } else {
        if subaccount_index.is_some() {
            return Err(VulcanError::validation(
                "SUBACCOUNT_REQUIRES_ISOLATED",
                "--subaccount-index can only be used with --isolated.",
            ));
        }
        reject_isolated_only(ctx, symbol).await?;

        let mut ticket_builder = phoenix_rise::core::LimitOrderTicket::builder()
            .authority(authority)
            .trader_account(trader_pda)
            .symbol(symbol)
            .side(side)
            .price(price)
            .num_base_lots(num_base_lots)
            .order_flags(order_flags(reduce_only));
        if let Some(bracket) = bracket.clone() {
            ticket_builder =
                ticket_builder.bracket_leg_ticket(bracket_ticket(ctx.rpc_client_async(), bracket));
        }
        let ticket = ticket_builder
            .build()
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
        let mut ixs = builder
            .place_limit_order(ticket)
            .await
            .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
        if bracket.is_some() {
            let init_ixs =
                conditional_orders_init_ixs_if_needed(ctx, &builder, authority, trader_pda).await?;
            insert_before_first_order_or_conditional_ix(&mut ixs, init_ixs);
        }
        (ixs, None)
    };

    let num_ixs = ixs.len();
    let sig = send_or_dry_run(ctx, ixs, &wallet).await?;

    let side_str = match side {
        Side::Bid => "buy",
        Side::Ask => "sell",
    };

    Ok(OrderResult {
        action: format!("limit-{}", side_str),
        symbol: symbol.to_string(),
        side: side_str.to_string(),
        size: num_base_lots as f64,
        price: Some(price),
        subaccount_index: placed_subaccount,
        tp,
        sl,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
        quoted_mark: None,
        slippage_bps: None,
        worst_price: None,
    })
}

/// Multi-limit instructions. Without TP/SL every leg goes in one
/// `place_multi_limit_order_v2` (post-only, with `slide` and `reduce_only`).
/// With TP/SL on any leg, each leg becomes a post-only
/// `place_limit_order_with_conditionals` honoring the same `slide` and
/// `reduce_only`, because the multi-limit instruction carries no conditionals.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn multi_limit_order_ixs(
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    rpc_client: Arc<AsyncRpc>,
    authority: Pubkey,
    trader_pda: Pubkey,
    symbol: &str,
    bids: &[MultiLimitLeg],
    asks: &[MultiLimitLeg],
    slide: bool,
    reduce_only: bool,
) -> Result<Vec<Ix>, VulcanError> {
    let any_bracket = bids
        .iter()
        .chain(asks.iter())
        .any(|leg| leg.tp.is_some() || leg.sl.is_some());

    if !any_bracket {
        let bid_tuples: Vec<(f64, u64)> = bids.iter().map(|l| (l.price, l.size_lots)).collect();
        let ask_tuples: Vec<(f64, u64)> = asks.iter().map(|l| (l.price, l.size_lots)).collect();
        return builder
            .build_multi_limit_order_v2(
                authority,
                trader_pda,
                symbol,
                &bid_tuples,
                &ask_tuples,
                slide,
                reduce_only,
                0,
            )
            .map_err(|e| VulcanError::api("BUILD_MULTI_ORDER_FAILED", e.to_string()));
    }

    let mut all_ixs = Vec::new();
    for (legs, side) in [(bids, Side::Bid), (asks, Side::Ask)] {
        for leg in legs {
            let mut ticket_builder = phoenix_rise::core::LimitOrderTicket::builder()
                .authority(authority)
                .trader_account(trader_pda)
                .symbol(symbol)
                .side(side)
                .price(leg.price)
                .num_base_lots(leg.size_lots)
                .order_flags(order_flags(reduce_only))
                .post_only(slide);
            if let Some(bracket) = bracket_leg_orders(leg.tp, leg.sl) {
                ticket_builder =
                    ticket_builder.bracket_leg_ticket(bracket_ticket(rpc_client.clone(), bracket));
            }
            let ticket = ticket_builder
                .build()
                .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?;
            all_ixs.extend(
                builder
                    .place_limit_order(ticket)
                    .await
                    .map_err(|e| VulcanError::api("BUILD_ORDER_FAILED", e.to_string()))?,
            );
        }
    }
    Ok(all_ixs)
}

pub async fn execute_multi_limit_order_inner(
    ctx: &AppContext,
    symbol: &str,
    bids: Vec<MultiLimitLeg>,
    asks: Vec<MultiLimitLeg>,
    slide: bool,
    reduce_only: bool,
) -> Result<MultiLimitOrderResult, VulcanError> {
    let (wallet, authority, trader_pda) = resolve_wallet_and_pda(ctx, None).await?;
    let builder = ctx.tx_builder().await?;

    let metadata = ctx.metadata().await?;
    if metadata.is_isolated_only(symbol) {
        return Err(VulcanError::validation(
            "ISOLATED_ONLY_MARKET",
            format!(
                "{} is isolated-only. Multi-limit orders are not supported for isolated markets.",
                symbol
            ),
        ));
    }

    let any_bracket = bids
        .iter()
        .chain(asks.iter())
        .any(|leg| leg.tp.is_some() || leg.sl.is_some());

    let mut ixs = multi_limit_order_ixs(
        &builder,
        ctx.rpc_client_async(),
        authority,
        trader_pda,
        symbol,
        &bids,
        &asks,
        slide,
        reduce_only,
    )
    .await?;
    if any_bracket {
        let init_ixs =
            conditional_orders_init_ixs_if_needed(ctx, &builder, authority, trader_pda).await?;
        insert_before_first_order_or_conditional_ix(&mut ixs, init_ixs);
    }

    let num_ixs = ixs.len();
    let sig = if any_bracket {
        // Each place_limit_order_with_conditionals ix burns ~145k CUs; size the
        // tx budget so all N legs fit (capped at Solana's 1.4M per-tx max).
        let cu_limit = ((num_ixs as u32).saturating_mul(175_000)).saturating_add(100_000);
        send_or_dry_run_with_cu_limit(ctx, ixs, &wallet, cu_limit).await?
    } else {
        send_or_dry_run(ctx, ixs, &wallet).await?
    };

    let entries = |legs: &[MultiLimitLeg], side: &str| -> Vec<MultiLimitOrderEntry> {
        legs.iter()
            .map(|l| MultiLimitOrderEntry {
                side: side.to_string(),
                price: l.price,
                size: l.size_lots,
                tp: l.tp,
                sl: l.sl,
            })
            .collect()
    };

    Ok(MultiLimitOrderResult {
        action: "multi-limit".to_string(),
        symbol: symbol.to_string(),
        bids: entries(&bids, "buy"),
        asks: entries(&asks, "sell"),
        slide,
        reduce_only,
        per_leg_brackets: any_bracket,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_limit_order(
    ctx: &AppContext,
    symbol: &str,
    size: f64,
    price: f64,
    side: Side,
    tp: Option<f64>,
    sl: Option<f64>,
    isolated: bool,
    collateral: Option<f64>,
    collateral_asset: Option<&str>,
    subaccount_index: Option<u8>,
    reduce_only: bool,
) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm trade, or --dry-run to simulate",
        ));
    }

    let result = execute_limit_order_inner(
        ctx,
        symbol,
        size,
        price,
        side,
        tp,
        sl,
        isolated,
        collateral,
        collateral_asset,
        subaccount_index,
        reduce_only,
    )
    .await?;

    let side_str = &result.side;
    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({
            "command": format!("trade limit-{}", side_str),
            "symbol": symbol,
            "dry_run": ctx.dry_run,
        }),
    );
    Ok(())
}

/// Open limit orders chosen for cancellation, grouped by subaccount.
#[derive(Debug, Default)]
struct LimitOrderCancelSelection {
    order_ids: Vec<String>,
    cancel_ids_by_subaccount: BTreeMap<u8, Vec<phoenix_rise::ix::types::CancelId>>,
}

/// Select open limit orders on `symbol_upper` straight from the raw
/// trader-state snapshot. Uses only on-chain identifiers (price ticks and
/// sequence numbers), so cancelling never waits on price hydration. With
/// `requested_order_ids`, every requested ID must match an open order.
fn select_limit_orders_for_cancel(
    snapshot: &crate::commands::trader_state::TraderStateSnapshot,
    symbol_upper: &str,
    requested_order_ids: Option<&[String]>,
) -> Result<LimitOrderCancelSelection, VulcanError> {
    let mut selection = LimitOrderCancelSelection::default();
    for subaccount in &snapshot.subaccounts {
        for market in subaccount
            .orders
            .iter()
            .filter(|m| m.symbol.eq_ignore_ascii_case(symbol_upper))
        {
            for row in market
                .orders
                .iter()
                .filter(|row| crate::commands::trader_state::status_is_open(&row.status))
            {
                if let Some(ids) = requested_order_ids {
                    if !ids.contains(&row.order_sequence_number) {
                        continue;
                    }
                }
                let (Ok(price_ticks), Ok(sequence)) = (
                    row.price_ticks.parse::<u64>(),
                    row.order_sequence_number.parse::<u64>(),
                ) else {
                    continue;
                };
                selection
                    .cancel_ids_by_subaccount
                    .entry(subaccount.subaccount_index)
                    .or_default()
                    .push(phoenix_rise::ix::types::CancelId::new(
                        price_ticks,
                        sequence,
                    ));
                selection.order_ids.push(row.order_sequence_number.clone());
            }
        }
    }

    if let Some(ids) = requested_order_ids {
        let missing: Vec<_> = ids
            .iter()
            .filter(|id| !selection.order_ids.contains(id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(VulcanError::validation(
                "INVALID_ORDER_IDS",
                format!(
                    "No matching open orders found for requested IDs: {}",
                    missing.join(", ")
                ),
            ));
        }
    }
    Ok(selection)
}

/// Symbols with at least one open limit order in the snapshot, uppercased
/// and sorted.
fn symbols_with_open_orders(
    snapshot: &crate::commands::trader_state::TraderStateSnapshot,
) -> Vec<String> {
    let symbols: std::collections::BTreeSet<String> = snapshot
        .subaccounts
        .iter()
        .flat_map(|s| s.orders.iter())
        .filter(|m| {
            m.orders
                .iter()
                .any(|row| crate::commands::trader_state::status_is_open(&row.status))
        })
        .map(|m| m.symbol.to_ascii_uppercase())
        .collect();
    symbols.into_iter().collect()
}

pub async fn execute_cancel_inner(
    ctx: &AppContext,
    symbol: &str,
    order_ids: Vec<String>,
) -> Result<CancelResult, VulcanError> {
    let (wallet, authority, _trader_pda) = resolve_wallet_and_pda(ctx, None).await?;
    let symbol_upper = symbol.to_ascii_uppercase();
    let state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;

    let selection =
        select_limit_orders_for_cancel(&state.snapshot, &symbol_upper, Some(order_ids.as_slice()))?;
    if selection.cancel_ids_by_subaccount.is_empty() {
        return Err(VulcanError::validation(
            "INVALID_ORDER_IDS",
            "No matching open orders found for the provided IDs",
        ));
    }

    let builder = ctx.tx_builder().await?;
    let mut ixs = Vec::new();
    for (subaccount_index, cancel_ids) in selection.cancel_ids_by_subaccount {
        let trader_pda =
            TraderKey::derive_pda(&authority, state.trader_pda_index, subaccount_index);
        ixs.extend(
            builder
                .build_cancel_orders(authority, trader_pda, &symbol_upper, cancel_ids)
                .map_err(|e| VulcanError::api("BUILD_CANCEL_FAILED", e.to_string()))?,
        );
    }

    let num_ixs = ixs.len();
    let sig = send_or_dry_run(ctx, ixs, &wallet).await?;

    Ok(CancelResult {
        symbol: symbol.to_string(),
        cancelled_ids: selection.order_ids,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
    })
}

async fn execute_cancel(
    ctx: &AppContext,
    symbol: &str,
    order_ids: Vec<String>,
) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm cancellation, or --dry-run to simulate",
        ));
    }

    let result = execute_cancel_inner(ctx, symbol, order_ids).await?;

    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({ "command": "trade cancel", "symbol": symbol, "dry_run": ctx.dry_run }),
    );
    Ok(())
}

/// `cancel_all` instructions for every subaccount holding open orders on
/// `symbol_upper`, plus the IDs those orders had in the snapshot.
fn cancel_all_ixs_for_symbol(
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    authority: Pubkey,
    state: &crate::commands::trader_state::TraderStateResponse,
    symbol_upper: &str,
) -> Result<(Vec<String>, Vec<solana_sdk::instruction::Instruction>), VulcanError> {
    let selection = select_limit_orders_for_cancel(&state.snapshot, symbol_upper, None)?;
    let mut ixs = Vec::new();
    for subaccount_index in selection.cancel_ids_by_subaccount.keys() {
        let trader_pda =
            TraderKey::derive_pda(&authority, state.trader_pda_index, *subaccount_index);
        ixs.extend(
            builder
                .build_cancel_all_orders(authority, trader_pda, symbol_upper)
                .map_err(|e| VulcanError::api("BUILD_CANCEL_FAILED", e.to_string()))?,
        );
    }
    Ok((selection.order_ids, ixs))
}

/// Cancel every open order on one market using an already-resolved wallet
/// and trader-state snapshot.
async fn cancel_all_on_symbol(
    ctx: &AppContext,
    wallet: &ResolvedSigner,
    authority: Pubkey,
    state: &crate::commands::trader_state::TraderStateResponse,
    symbol: &str,
) -> Result<CancelResult, VulcanError> {
    let symbol_upper = symbol.to_ascii_uppercase();
    let builder = ctx.tx_builder().await?;
    let (cancelled_ids, ixs) =
        cancel_all_ixs_for_symbol(&builder, authority, state, &symbol_upper)?;
    if ixs.is_empty() {
        return Ok(CancelResult {
            symbol: symbol.to_string(),
            cancelled_ids,
            dry_run: ctx.dry_run,
            tx_signature: None,
            num_instructions: 0,
        });
    }
    let num_ixs = ixs.len();
    let sig = send_or_dry_run(ctx, ixs, wallet).await?;
    Ok(CancelResult {
        symbol: symbol.to_string(),
        cancelled_ids,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
    })
}

pub async fn execute_cancel_all_inner(
    ctx: &AppContext,
    symbol: &str,
) -> Result<CancelResult, VulcanError> {
    let (wallet, authority, _trader_pda) = resolve_wallet_and_pda(ctx, None).await?;
    let state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    cancel_all_on_symbol(ctx, &wallet, authority, &state, symbol).await
}

async fn execute_cancel_all(ctx: &AppContext, symbol: &str) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm cancellation, or --dry-run to simulate",
        ));
    }

    let result = execute_cancel_all_inner(ctx, symbol).await?;

    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({ "command": "trade cancel-all", "symbol": symbol, "dry_run": ctx.dry_run }),
    );
    Ok(())
}

/// One market whose batch step failed. A failed step never hides the
/// signatures of steps that already landed.
#[derive(Debug, Clone, Serialize)]
pub struct BatchItemFailure {
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subaccount_index: Option<u8>,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    /// Set when the transaction was sent but its outcome is unknown or failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_signature: Option<String>,
}

impl BatchItemFailure {
    pub(crate) fn from_error(
        symbol: &str,
        subaccount_index: Option<u8>,
        err: &VulcanError,
    ) -> Self {
        Self {
            symbol: symbol.to_string(),
            subaccount_index,
            code: err.code.clone(),
            message: err.message.clone(),
            retryable: err.category.is_retryable(),
            tx_signature: err.tx_signature.clone(),
        }
    }
}

/// Split per-market outcomes into the succeeded results and the failures.
fn aggregate_cancel_results(
    outcomes: Vec<(String, Result<CancelResult, VulcanError>)>,
    dry_run: bool,
) -> CancelAllMarketsResult {
    let mut per_market = Vec::new();
    let mut failed = Vec::new();
    for (symbol, outcome) in outcomes {
        match outcome {
            Ok(result) => per_market.push(result),
            Err(err) => failed.push(BatchItemFailure::from_error(&symbol, None, &err)),
        }
    }
    let total_cancelled = per_market.iter().map(|r| r.cancelled_ids.len()).sum();
    let markets_touched = per_market
        .iter()
        .filter(|r| !r.cancelled_ids.is_empty())
        .count();
    CancelAllMarketsResult {
        per_market,
        failed,
        total_cancelled,
        markets_touched,
        dry_run,
    }
}

/// Cancel open orders on every market. The wallet is unlocked once and each
/// market is its own transaction; a failing market is reported in `failed`
/// without dropping the markets already cancelled.
pub async fn execute_cancel_all_markets_inner(
    ctx: &AppContext,
) -> Result<CancelAllMarketsResult, VulcanError> {
    let (wallet, authority, _trader_pda) = resolve_wallet_and_pda(ctx, None).await?;
    let state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;

    let mut outcomes = Vec::new();
    for symbol in symbols_with_open_orders(&state.snapshot) {
        let outcome = cancel_all_on_symbol(ctx, &wallet, authority, &state, &symbol).await;
        outcomes.push((symbol, outcome));
    }
    Ok(aggregate_cancel_results(outcomes, ctx.dry_run))
}

async fn execute_cancel_all_markets(ctx: &AppContext) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm cancelling orders across all markets, or --dry-run to simulate",
        ));
    }

    let result = execute_cancel_all_markets_inner(ctx).await?;

    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({ "command": "trade cancel-all", "scope": "all-markets", "dry_run": ctx.dry_run }),
    );
    Ok(())
}

pub async fn execute_orders_inner(
    ctx: &AppContext,
    symbol: Option<&str>,
) -> Result<OrdersResult, VulcanError> {
    let authority = resolve_authority(ctx)?;
    let bundle =
        crate::commands::trader_state::fetch_trader_state_bundle(ctx, &authority, 0).await?;
    Ok(project_orders(&bundle, symbol))
}

pub(crate) fn project_orders(
    bundle: &crate::commands::trader_state::TraderStateBundle,
    symbol: Option<&str>,
) -> OrdersResult {
    let mut orders = crate::commands::conditional_orders::trader_state_limit_orders_to_order_infos(
        &bundle.order_data.limit_orders,
        symbol,
    );
    orders.extend(
        crate::commands::conditional_orders::triggers_to_order_infos(
            &bundle.order_data.conditional_triggers,
            symbol,
        ),
    );

    OrdersResult {
        symbol: symbol.map(|s| s.to_ascii_uppercase()),
        orders,
    }
}

async fn execute_orders(ctx: &AppContext, symbol: Option<&str>) -> Result<(), VulcanError> {
    let result = execute_orders_inner(ctx, symbol).await?;

    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({ "command": "trade orders", "symbol": symbol }),
    );

    if ctx.watch {
        let authority = resolve_authority(ctx)?;
        let sym = symbol.map(|s| s.to_string());
        crate::watch::watch_loop(ctx, crate::watch::WatchKind::TraderState(authority), || {
            let sym = sym.clone();
            async move {
                let result = execute_orders_inner(ctx, sym.as_deref()).await?;
                render_success(
                    ctx.output_format,
                    &result,
                    serde_json::json!({ "command": "trade orders", "symbol": sym }),
                );
                Ok(())
            }
        })
        .await?;
    }

    Ok(())
}

// ── TP/SL result types ─────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct TpSlLevelOut {
    pub price: f64,
    pub size_lots: u64,
}

#[derive(Debug, Serialize)]
pub struct SetTpSlResult {
    pub symbol: String,
    pub side: String,
    pub tp_levels: Vec<TpSlLevelOut>,
    pub sl_levels: Vec<TpSlLevelOut>,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
}

impl TableRenderable for SetTpSlResult {
    fn render_table(&self) {
        if self.dry_run {
            println!(
                "[DRY RUN] Would set TP/SL on {} {} position:",
                self.symbol, self.side
            );
        } else {
            println!("TP/SL set on {} {} position:", self.symbol, self.side);
        }
        for lvl in &self.tp_levels {
            println!(
                "  Take profit: ${:.4} ({} base lots)",
                lvl.price, lvl.size_lots
            );
        }
        for lvl in &self.sl_levels {
            println!(
                "  Stop loss:   ${:.4} ({} base lots)",
                lvl.price, lvl.size_lots
            );
        }
        println!("  Instructions: {}", self.num_instructions);
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CancelTpSlResult {
    pub symbol: String,
    pub cancelled_tp: bool,
    pub cancelled_sl: bool,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    pub num_instructions: usize,
}

impl TableRenderable for CancelTpSlResult {
    fn render_table(&self) {
        let mut legs = Vec::new();
        if self.cancelled_tp {
            legs.push("TP");
        }
        if self.cancelled_sl {
            legs.push("SL");
        }
        if self.dry_run {
            println!(
                "[DRY RUN] Would cancel {} on {}:",
                legs.join("/"),
                self.symbol
            );
        } else {
            println!("Cancelled {} on {}:", legs.join("/"), self.symbol);
        }
        println!("  Instructions: {}", self.num_instructions);
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

// ── set-tpsl ───────────────────────────────────────────────────────────

pub async fn execute_set_tpsl_inner(
    ctx: &AppContext,
    symbol: &str,
    tp_levels: Vec<TpSlInput>,
    sl_levels: Vec<TpSlInput>,
) -> Result<SetTpSlResult, VulcanError> {
    if tp_levels.is_empty() && sl_levels.is_empty() {
        return Err(VulcanError::validation(
            "NO_TP_SL",
            "Specify at least one TP or SL level",
        ));
    }

    let (wallet, authority, _) = resolve_wallet_and_pda(ctx, None).await?;
    let symbol_upper = symbol.to_ascii_uppercase();

    let trader_state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    let (subaccount, pos) = trader_state.find_position(&symbol_upper).ok_or_else(|| {
        VulcanError::validation(
            "NO_POSITION",
            format!(
                "No open position for '{}'. TP/SL requires an existing position.",
                symbol
            ),
        )
    })?;

    let is_long = pos.is_long();
    let primary_side = if is_long { Side::Bid } else { Side::Ask };
    let side_str = if is_long { "Long" } else { "Short" };
    let position_lots = pos.abs_base_lots();
    let trader_pda = TraderKey::derive_pda(
        &authority,
        trader_state.trader_pda_index,
        subaccount.subaccount_index,
    );

    // Resolve every input level to an explicit base-lot size. We pin sizes
    // (rather than using the SDK default `size_percent: 100`) so on-chain
    // `max_size` is non-zero and Phoenix UI / keepers behave correctly.
    let resolved_tp = resolve_tpsl_levels(ctx, &symbol_upper, &tp_levels, position_lots).await?;
    let resolved_sl = resolve_tpsl_levels(ctx, &symbol_upper, &sl_levels, position_lots).await?;

    let total_tp: u64 = resolved_tp.iter().map(|l| l.size_lots).sum();
    let total_sl: u64 = resolved_sl.iter().map(|l| l.size_lots).sum();
    if total_tp > position_lots {
        return Err(VulcanError::validation(
            "TP_SIZE_EXCEEDS_POSITION",
            format!(
                "Sum of TP level sizes ({} lots) exceeds position size ({} lots)",
                total_tp, position_lots
            ),
        ));
    }
    if total_sl > position_lots {
        return Err(VulcanError::validation(
            "SL_SIZE_EXCEEDS_POSITION",
            format!(
                "Sum of SL level sizes ({} lots) exceeds position size ({} lots)",
                total_sl, position_lots
            ),
        ));
    }

    let builder = ctx.tx_builder().await?;
    let mut all_ixs =
        conditional_orders_init_ixs_if_needed(ctx, &builder, authority, trader_pda).await?;
    all_ixs.extend(position_tpsl_ixs(
        &builder,
        authority,
        trader_pda,
        &symbol_upper,
        primary_side,
        &resolved_tp,
        &resolved_sl,
    )?);

    let num_ixs = all_ixs.len();
    let sig = send_or_dry_run(ctx, all_ixs, &wallet).await?;

    Ok(SetTpSlResult {
        symbol: symbol_upper,
        side: side_str.to_string(),
        tp_levels: resolved_tp,
        sl_levels: resolved_sl,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
    })
}

/// Position conditional orders for each resolved TP and SL level, one
/// `place_position_conditional_order` per level with an explicit base-lot size.
fn position_tpsl_ixs(
    builder: &phoenix_rise::core::PhoenixTxBuilder<'_>,
    authority: Pubkey,
    trader_pda: Pubkey,
    symbol: &str,
    primary_side: Side,
    tp_levels: &[TpSlLevelOut],
    sl_levels: &[TpSlLevelOut],
) -> Result<Vec<solana_sdk::instruction::Instruction>, VulcanError> {
    let leg = |level: &TpSlLevelOut| {
        BracketLeg::new(level.price).with_size(BracketLegSize::BaseLots(level.size_lots))
    };
    let brackets = tp_levels
        .iter()
        .map(|level| BracketLegOrders {
            take_profit: Some(leg(level)),
            stop_loss: None,
        })
        .chain(sl_levels.iter().map(|level| BracketLegOrders {
            take_profit: None,
            stop_loss: Some(leg(level)),
        }));
    let mut ixs = Vec::new();
    for bracket in brackets {
        ixs.extend(
            builder
                .build_bracket_leg_orders(authority, trader_pda, symbol, primary_side, &bracket)
                .map_err(|e| VulcanError::api("BUILD_TPSL_FAILED", e.to_string()))?,
        );
    }
    Ok(ixs)
}

async fn resolve_tpsl_levels(
    ctx: &AppContext,
    symbol: &str,
    inputs: &[TpSlInput],
    position_lots: u64,
) -> Result<Vec<TpSlLevelOut>, VulcanError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let full_count = inputs
        .iter()
        .filter(|i| matches!(i.size, TpSlSize::Full))
        .count();
    if inputs.len() > 1 && full_count > 0 {
        return Err(VulcanError::validation(
            "TPSL_FULL_WITH_MULTI_LEVEL",
            "When using multiple TP/SL levels on a side, every level must specify an explicit size",
        ));
    }
    let mut out = Vec::with_capacity(inputs.len());
    for inp in inputs {
        let size_lots = match inp.size {
            TpSlSize::Full => position_lots,
            TpSlSize::Lots(n) => n,
            TpSlSize::Tokens(t) => tokens_to_base_lots(ctx, symbol, t).await? as u64,
        };
        if size_lots == 0 {
            return Err(VulcanError::validation(
                "TPSL_SIZE_TOO_SMALL",
                format!("Resolved TP/SL size is 0 base lots for price {}", inp.price),
            ));
        }
        out.push(TpSlLevelOut {
            price: inp.price,
            size_lots,
        });
    }
    Ok(out)
}

async fn execute_set_tpsl(
    ctx: &AppContext,
    symbol: &str,
    tp_levels: Vec<TpSlInput>,
    sl_levels: Vec<TpSlInput>,
) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm, or --dry-run to simulate",
        ));
    }

    let result = execute_set_tpsl_inner(ctx, symbol, tp_levels, sl_levels).await?;
    let symbol_upper = result.symbol.clone();

    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({
            "command": "trade set-tpsl",
            "symbol": symbol_upper,
            "dry_run": ctx.dry_run,
        }),
    );
    Ok(())
}

// ── cancel-tpsl ────────────────────────────────────────────────────────

pub async fn execute_cancel_tpsl_inner(
    ctx: &AppContext,
    symbol: &str,
    cancel_tp: bool,
    cancel_sl: bool,
) -> Result<CancelTpSlResult, VulcanError> {
    if !cancel_tp && !cancel_sl {
        return Err(VulcanError::validation(
            "NO_TP_SL",
            "Specify at least one of --tp or --sl to cancel",
        ));
    }

    let (wallet, authority, _) = resolve_wallet_and_pda(ctx, None).await?;
    let symbol_upper = symbol.to_ascii_uppercase();

    // Raw snapshot plus cached exchange metadata only: cancelling TP/SL must
    // not wait on market-price or spot-oracle hydration.
    let state =
        crate::commands::trader_state::fetch_trader_state_snapshot(ctx, &authority, 0).await?;
    let metadata = ctx.metadata().await?;
    let (subaccount, pos) = state.find_position(&symbol_upper).ok_or_else(|| {
        VulcanError::validation("NO_POSITION", format!("No open position for '{}'", symbol))
    })?;
    let market = metadata.get_market(&symbol_upper).ok_or_else(|| {
        VulcanError::validation(
            "UNKNOWN_MARKET",
            format!("Unknown market: {}", symbol_upper),
        )
    })?;

    let trader_pda = TraderKey::derive_pda(
        &authority,
        state.trader_pda_index,
        subaccount.subaccount_index,
    );
    let triggers =
        crate::commands::conditional_orders::project_trader_state_triggers_for_subaccount(
            &state.snapshot,
            subaccount.subaccount_index,
            metadata,
        );
    let selection = TpSlCancelSelection {
        cancel_tp,
        cancel_sl,
        is_long: pos.is_long(),
    };

    // Trader-state conditional IDs encode the on-chain conditional-order
    // index, so the normal case needs no RPC. Fall back to decoding the
    // ConditionalOrderCollection when an ID is missing or malformed.
    let ixs = match api_conditional_cancel_ixs(
        authority,
        trader_pda,
        market,
        &triggers,
        &symbol_upper,
        selection,
    )? {
        Some(ixs) if !ixs.is_empty() => ixs,
        _ => match crate::commands::conditional_orders::fetch_conditional_orders(ctx, trader_pda)
            .await?
        {
            Some(collection) => collection_conditional_cancel_ixs(
                authority,
                trader_pda,
                market,
                &collection,
                selection,
            )?,
            None => Vec::new(),
        },
    };

    if ixs.is_empty() {
        return Err(VulcanError::validation(
            "NO_TP_SL_ORDERS",
            format!("No matching active TP/SL orders found for '{}'", symbol),
        ));
    }

    let num_ixs = ixs.len();
    let sig = send_or_dry_run(ctx, ixs, &wallet).await?;

    Ok(CancelTpSlResult {
        symbol: symbol_upper,
        cancelled_tp: cancel_tp,
        cancelled_sl: cancel_sl,
        dry_run: ctx.dry_run,
        tx_signature: sig,
        num_instructions: num_ixs,
    })
}

/// Which TP/SL legs to cancel on a position.
#[derive(Debug, Clone, Copy)]
struct TpSlCancelSelection {
    cancel_tp: bool,
    cancel_sl: bool,
    is_long: bool,
}

impl TpSlCancelSelection {
    /// `(cancel greater-than trigger, cancel less-than trigger)`: a long's TP
    /// fires above the price and its SL below; a short's are reversed.
    fn directions(self) -> (bool, bool) {
        if self.is_long {
            (self.cancel_tp, self.cancel_sl)
        } else {
            (self.cancel_sl, self.cancel_tp)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConditionalTriggerDirection {
    Greater,
    Less,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedConditionalOrderId {
    conditional_order_index: u8,
    direction: ConditionalTriggerDirection,
}

fn parse_conditional_order_id(
    order_id: &str,
    expected_kind: crate::commands::conditional_orders::TriggerKind,
    expected_asset_id: u32,
) -> Option<ParsedConditionalOrderId> {
    let mut parts = order_id.split('-');
    let prefix = parts.next()?;
    let asset_id = parts.next()?.parse::<u32>().ok()?;
    let conditional_order_index = parts.next()?.parse::<u8>().ok()?;
    if !(1..=191).contains(&conditional_order_index) {
        return None;
    }
    let direction = match parts.next()? {
        "gt" => ConditionalTriggerDirection::Greater,
        "lt" => ConditionalTriggerDirection::Less,
        _ => return None,
    };
    if parts.next().is_some() {
        return None;
    }

    let expected_prefix = match expected_kind {
        crate::commands::conditional_orders::TriggerKind::TakeProfit => "ctp",
        crate::commands::conditional_orders::TriggerKind::StopLoss => "csl",
    };
    if prefix != expected_prefix || asset_id != expected_asset_id {
        return None;
    }

    Some(ParsedConditionalOrderId {
        conditional_order_index,
        direction,
    })
}

fn market_orderbook(
    market: &phoenix_rise::api::ExchangeMarketConfig,
) -> Result<Pubkey, VulcanError> {
    Pubkey::from_str(&market.market_pubkey)
        .map_err(|e| VulcanError::validation("INVALID_MARKET_PUBKEY", e.to_string()))
}

/// Per-index `cancel_conditional_order` instructions from trader-state
/// conditional trigger IDs. Returns `Ok(None)` when an ID cannot be parsed or
/// validated, so the caller decodes the on-chain collection instead.
fn api_conditional_cancel_ixs(
    authority: Pubkey,
    trader_pda: Pubkey,
    market: &phoenix_rise::api::ExchangeMarketConfig,
    triggers: &[crate::commands::conditional_orders::ConditionalTriggerView],
    symbol_upper: &str,
    selection: TpSlCancelSelection,
) -> Result<Option<Vec<solana_sdk::instruction::Instruction>>, VulcanError> {
    let orderbook = market_orderbook(market)?;
    let mut by_index: BTreeMap<u8, (bool, bool)> = BTreeMap::new();

    for trigger in triggers
        .iter()
        .filter(|t| t.symbol.eq_ignore_ascii_case(symbol_upper))
    {
        let should_cancel = match trigger.kind {
            crate::commands::conditional_orders::TriggerKind::TakeProfit => selection.cancel_tp,
            crate::commands::conditional_orders::TriggerKind::StopLoss => selection.cancel_sl,
        };
        if !should_cancel {
            continue;
        }

        let Some(parsed) =
            parse_conditional_order_id(&trigger.order_id, trigger.kind, market.asset_id)
        else {
            return Ok(None);
        };

        let entry = by_index
            .entry(parsed.conditional_order_index)
            .or_insert((false, false));
        match parsed.direction {
            ConditionalTriggerDirection::Greater => entry.0 = true,
            ConditionalTriggerDirection::Less => entry.1 = true,
        }
    }

    by_index
        .into_iter()
        .filter(|(_, (greater, less))| *greater || *less)
        .map(|(index, (greater, less))| {
            build_cancel_conditional_order_ix(
                authority, trader_pda, orderbook, index, greater, less,
            )
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Per-index `cancel_conditional_order` instructions for every active leg in
/// the on-chain `ConditionalOrderCollection` matching the selection.
///
/// `disable_first` disables `greater_trigger_order` (long TP / short SL) and
/// `disable_second` disables `less_trigger_order` (long SL / short TP),
/// matching the on-chain `cancel_trigger(disable_greater, disable_less)`.
fn collection_conditional_cancel_ixs(
    authority: Pubkey,
    trader_pda: Pubkey,
    market: &phoenix_rise::api::ExchangeMarketConfig,
    collection: &phoenix_rise::accounts::owned::ConditionalOrderCollection,
    selection: TpSlCancelSelection,
) -> Result<Vec<solana_sdk::instruction::Instruction>, VulcanError> {
    let orderbook = market_orderbook(market)?;
    let (cancel_greater, cancel_less) = selection.directions();

    let mut ixs = Vec::new();
    for (index, order) in collection.active_orders() {
        if order.asset_id != market.asset_id {
            continue;
        }
        let disable_first = cancel_greater && order.greater_trigger_order.is_active;
        let disable_second = cancel_less && order.less_trigger_order.is_active;
        if !disable_first && !disable_second {
            continue;
        }
        ixs.push(build_cancel_conditional_order_ix(
            authority,
            trader_pda,
            orderbook,
            index,
            disable_first,
            disable_second,
        )?);
    }
    Ok(ixs)
}

fn build_cancel_conditional_order_ix(
    authority: Pubkey,
    trader_pda: Pubkey,
    orderbook: Pubkey,
    conditional_order_index: u8,
    disable_first: bool,
    disable_second: bool,
) -> Result<solana_sdk::instruction::Instruction, VulcanError> {
    let params = phoenix_rise::ix::conditional_order::CancelConditionalOrderParams::builder()
        .trader_account(trader_pda)
        .trader_wallet(authority)
        .orderbook(orderbook)
        .conditional_order_index(conditional_order_index)
        .disable_first(disable_first)
        .disable_second(disable_second)
        .build()
        .map_err(|e| VulcanError::api("BUILD_CANCEL_COND_FAILED", e.to_string()))?;
    let ix = phoenix_rise::ix::conditional_order::create_cancel_conditional_order_ix(params)
        .map_err(|e| VulcanError::api("BUILD_CANCEL_COND_FAILED", e.to_string()))?;
    Ok(ix.into())
}

async fn execute_cancel_tpsl(
    ctx: &AppContext,
    symbol: &str,
    cancel_tp: bool,
    cancel_sl: bool,
) -> Result<(), VulcanError> {
    if !ctx.yes && !ctx.dry_run {
        return Err(VulcanError::validation(
            "CONFIRMATION_REQUIRED",
            "Pass --yes to confirm, or --dry-run to simulate",
        ));
    }

    let result = execute_cancel_tpsl_inner(ctx, symbol, cancel_tp, cancel_sl).await?;
    let symbol_upper = result.symbol.clone();

    render_success(
        ctx.output_format,
        &result,
        serde_json::json!({
            "command": "trade cancel-tpsl",
            "symbol": symbol_upper,
            "dry_run": ctx.dry_run,
        }),
    );
    Ok(())
}

#[cfg(test)]
mod conditional_orders_init_tests {
    use super::*;

    fn test_ix(program_id: Pubkey, data: Vec<u8>) -> solana_sdk::instruction::Instruction {
        solana_sdk::instruction::Instruction {
            program_id,
            accounts: Vec::new(),
            data,
        }
    }

    fn phoenix_ix(discriminant: [u8; 8]) -> solana_sdk::instruction::Instruction {
        test_ix(*phoenix_rise::ix::PHOENIX_PROGRAM_ID, discriminant.to_vec())
    }

    #[test]
    fn inserts_init_before_first_market_order() {
        let setup_ix = test_ix(Pubkey::new_unique(), vec![1]);
        let init_ix = test_ix(Pubkey::new_unique(), vec![2]);
        let market_ix =
            phoenix_ix(phoenix_rise::ix::PhoenixInstruction::PlaceMarketOrder.discriminant());
        let conditional_ix = phoenix_ix(
            phoenix_rise::ix::PhoenixInstruction::PlacePositionConditionalOrder.discriminant(),
        );
        let mut ixs = vec![setup_ix.clone(), market_ix.clone(), conditional_ix.clone()];

        insert_before_first_order_or_conditional_ix(&mut ixs, vec![init_ix.clone()]);

        assert_eq!(ixs[0].data, setup_ix.data);
        assert_eq!(ixs[1].data, init_ix.data);
        assert_eq!(ixs[2].data, market_ix.data);
        assert_eq!(ixs[3].data, conditional_ix.data);
    }

    #[test]
    fn inserts_init_before_first_position_conditional_when_no_order_ix_exists() {
        let setup_ix = test_ix(Pubkey::new_unique(), vec![1]);
        let init_ix = test_ix(Pubkey::new_unique(), vec![2]);
        let conditional_ix = phoenix_ix(
            phoenix_rise::ix::PhoenixInstruction::PlacePositionConditionalOrder.discriminant(),
        );
        let mut ixs = vec![setup_ix.clone(), conditional_ix.clone()];

        insert_before_first_order_or_conditional_ix(&mut ixs, vec![init_ix.clone()]);

        assert_eq!(ixs[0].data, setup_ix.data);
        assert_eq!(ixs[1].data, init_ix.data);
        assert_eq!(ixs[2].data, conditional_ix.data);
    }
}

#[cfg(test)]
mod size_spec_tests {
    use super::*;

    #[test]
    fn lots_only_returns_lots_variant() {
        let spec = size_spec_from_inputs(Some(118.0), None, None).unwrap();
        assert!(matches!(spec, SizeSpec::Lots(n) if (n - 118.0).abs() < f64::EPSILON));
    }

    #[test]
    fn tokens_only_returns_tokens_variant() {
        let spec = size_spec_from_inputs(None, Some(1.18), None).unwrap();
        assert!(matches!(spec, SizeSpec::Tokens(n) if (n - 1.18).abs() < f64::EPSILON));
    }

    #[test]
    fn notional_only_returns_notional_variant() {
        let spec = size_spec_from_inputs(None, None, Some(100.0)).unwrap();
        assert!(matches!(spec, SizeSpec::Notional(n) if (n - 100.0).abs() < f64::EPSILON));
    }

    #[test]
    fn missing_all_three_is_validation_error() {
        let err = size_spec_from_inputs(None, None, None).unwrap_err();
        assert_eq!(err.code, "MISSING_SIZE");
    }

    #[test]
    fn providing_two_at_once_is_ambiguous() {
        let err = size_spec_from_inputs(Some(100.0), Some(1.0), None).unwrap_err();
        assert_eq!(err.code, "AMBIGUOUS_SIZE");
        let err = size_spec_from_inputs(Some(100.0), None, Some(50.0)).unwrap_err();
        assert_eq!(err.code, "AMBIGUOUS_SIZE");
        let err = size_spec_from_inputs(None, Some(1.0), Some(50.0)).unwrap_err();
        assert_eq!(err.code, "AMBIGUOUS_SIZE");
    }

    #[test]
    fn providing_all_three_is_ambiguous() {
        let err = size_spec_from_inputs(Some(100.0), Some(1.0), Some(50.0)).unwrap_err();
        assert_eq!(err.code, "AMBIGUOUS_SIZE");
    }
}

#[cfg(test)]
mod tpsl_input_tests {
    use super::*;

    #[test]
    fn legacy_single_tp_resolves_to_full_position() {
        let inputs = parse_cli_tpsl_levels("--tp", "--tp-level", Some(90.0), &Vec::new()).unwrap();
        assert_eq!(inputs.len(), 1);
        assert!((inputs[0].price - 90.0).abs() < f64::EPSILON);
        assert!(matches!(inputs[0].size, TpSlSize::Full));
    }

    #[test]
    fn level_with_explicit_size_parses_tokens() {
        let inputs = parse_cli_tpsl_levels(
            "--tp",
            "--tp-level",
            None,
            &["90:0.5".to_string(), "95:0.25".to_string()],
        )
        .unwrap();
        assert_eq!(inputs.len(), 2);
        assert!(matches!(inputs[0].size, TpSlSize::Tokens(t) if (t - 0.5).abs() < f64::EPSILON));
        assert!(matches!(inputs[1].size, TpSlSize::Tokens(t) if (t - 0.25).abs() < f64::EPSILON));
    }

    #[test]
    fn level_without_size_defaults_to_full() {
        let inputs =
            parse_cli_tpsl_levels("--sl", "--sl-level", None, &["140".to_string()]).unwrap();
        assert_eq!(inputs.len(), 1);
        assert!(matches!(inputs[0].size, TpSlSize::Full));
    }

    #[test]
    fn combining_single_and_levels_is_rejected() {
        let err = parse_cli_tpsl_levels("--tp", "--tp-level", Some(90.0), &["95:0.5".to_string()])
            .unwrap_err();
        assert_eq!(err.code, "TPSL_FLAG_CONFLICT");
    }

    #[test]
    fn unparseable_level_is_validation_error() {
        let err = parse_cli_tpsl_levels("--tp", "--tp-level", None, &["not-a-number".to_string()])
            .unwrap_err();
        assert_eq!(err.code, "TPSL_LEVEL_PARSE");
        let err =
            parse_cli_tpsl_levels("--tp", "--tp-level", None, &["90:not-a-number".to_string()])
                .unwrap_err();
        assert_eq!(err.code, "TPSL_LEVEL_PARSE");
    }
}

#[cfg(test)]
mod conditional_cancel_id_tests {
    use super::*;
    use crate::commands::conditional_orders::TriggerKind;

    #[test]
    fn parses_conditional_api_id_index_and_direction() {
        let parsed = parse_conditional_order_id("ctp-10-1-gt", TriggerKind::TakeProfit, 10)
            .expect("valid conditional TP id");
        assert_eq!(parsed.conditional_order_index, 1);
        assert_eq!(parsed.direction, ConditionalTriggerDirection::Greater);

        let parsed = parse_conditional_order_id("csl-10-2-lt", TriggerKind::StopLoss, 10)
            .expect("valid conditional SL id");
        assert_eq!(parsed.conditional_order_index, 2);
        assert_eq!(parsed.direction, ConditionalTriggerDirection::Less);
    }

    #[test]
    fn rejects_ids_that_should_use_rpc_fallback() {
        assert!(parse_conditional_order_id("tp-10-1-gt", TriggerKind::TakeProfit, 10).is_none());
        assert!(parse_conditional_order_id("ctp-11-1-gt", TriggerKind::TakeProfit, 10).is_none());
        assert!(
            parse_conditional_order_id("ctp-10-not-index-gt", TriggerKind::TakeProfit, 10)
                .is_none()
        );
        assert!(
            parse_conditional_order_id("ctp-10-1-unknown", TriggerKind::TakeProfit, 10).is_none()
        );
    }
}

#[cfg(test)]
mod reduce_only_tests {
    use super::*;
    use phoenix_rise::core::PhoenixTxBuilder;

    fn order_flags_for(reduce_only: bool) -> OrderFlags {
        let metadata = crate::commands::trader_state::tests::metadata(false);
        let builder = PhoenixTxBuilder::new(&metadata);
        let authority = Pubkey::new_from_array([7; 32]);
        let trader_pda = TraderKey::derive_pda(&authority, 0, 0);
        let ticket = market_order_ticket(authority, trader_pda, "SOL", Side::Ask, 25, reduce_only)
            .build()
            .expect("ticket builds");
        ticket
            .to_params(builder.order_ticket_metadata("SOL").expect("SOL metadata"))
            .expect("params resolve")
            .order_flags()
    }

    #[test]
    fn cross_market_order_carries_reduce_only_flag() {
        // `reduce_only` used to be dropped, sending a plain market order.
        assert_eq!(order_flags_for(true), OrderFlags::ReduceOnly);
        assert_eq!(order_flags_for(false), OrderFlags::None);
    }

    #[test]
    fn isolated_market_order_params_carry_reduce_only_flag() {
        let params = isolated_market_order_params(Side::Bid, 10, None, None, true);
        assert_eq!(params.order_flags, OrderFlags::ReduceOnly);
        assert!(params.allow_cross_and_isolated);
        let params = isolated_market_order_params(Side::Bid, 10, None, None, false);
        assert_eq!(params.order_flags, OrderFlags::None);
    }
}

#[cfg(test)]
mod send_outcome_tests {
    use super::*;
    use solana_rpc_client_api::client_error::{Error as ClientError, ErrorKind};
    use solana_rpc_client_api::request::{RpcError, RpcRequest, RpcResponseErrorData};
    use solana_sdk::signature::Signature;
    use solana_sdk::transaction::TransactionError;

    fn sig() -> Signature {
        Signature::from([9; 64])
    }

    #[test]
    fn preflight_and_onchain_errors_are_definitive() {
        let tx_err = ClientError::from(ErrorKind::TransactionError(
            TransactionError::InsufficientFundsForFee,
        ));
        assert_eq!(classify_send_error(&tx_err), SendErrorClass::Definitive);

        let rejected = ClientError::new_with_request(
            ErrorKind::RpcError(RpcError::RpcResponseError {
                code: -32002,
                message: "Transaction simulation failed".to_string(),
                data: RpcResponseErrorData::Empty,
            }),
            RpcRequest::SendTransaction,
        );
        assert_eq!(classify_send_error(&rejected), SendErrorClass::Definitive);
    }

    #[test]
    fn transport_and_confirmation_errors_are_ambiguous() {
        // The tx may already be on-chain: treating these as definitive made
        // callers resend a landed order.
        let timeout = ClientError::from(ErrorKind::RpcError(RpcError::ForUser(
            "unable to confirm transaction".to_string(),
        )));
        assert_eq!(classify_send_error(&timeout), SendErrorClass::Ambiguous);

        let io = ClientError::from(ErrorKind::Io(std::io::Error::other("connection reset")));
        assert_eq!(classify_send_error(&io), SendErrorClass::Ambiguous);

        let status_poll = ClientError::new_with_request(
            ErrorKind::RpcError(RpcError::RpcResponseError {
                code: -32005,
                message: "node is behind".to_string(),
                data: RpcResponseErrorData::Empty,
            }),
            RpcRequest::GetSignatureStatuses,
        );
        assert_eq!(classify_send_error(&status_poll), SendErrorClass::Ambiguous);
    }

    #[test]
    fn landed_ambiguous_send_reports_signature() {
        let result = resolve_ambiguous_send(&sig(), "timeout", ObservedSignatureStatus::Landed);
        assert_eq!(result.unwrap(), Some(sig().to_string()));
    }

    #[test]
    fn failed_ambiguous_send_is_tx_send_failed_with_signature() {
        let err = resolve_ambiguous_send(
            &sig(),
            "timeout",
            ObservedSignatureStatus::Failed("custom program error".to_string()),
        )
        .unwrap_err();
        assert_eq!(err.code, "TX_SEND_FAILED");
        assert_eq!(err.tx_signature, Some(sig().to_string()));
        assert!(err.message.contains(&sig().to_string()));
    }

    #[test]
    fn unresolved_ambiguous_send_is_status_unknown_with_signature() {
        for status in [
            ObservedSignatureStatus::NotFound,
            ObservedSignatureStatus::Pending,
            ObservedSignatureStatus::Unavailable("rpc down".to_string()),
        ] {
            let err = resolve_ambiguous_send(&sig(), "timeout", status).unwrap_err();
            assert_eq!(err.code, TX_STATUS_UNKNOWN);
            assert!(!err.category.is_retryable());
            assert_eq!(err.tx_signature, Some(sig().to_string()));
            assert!(err.message.contains(&sig().to_string()));
        }
    }

    #[test]
    fn definitive_send_failure_keeps_signature() {
        let err = tx_send_failed(&sig(), "simulation failed");
        assert_eq!(err.code, "TX_SEND_FAILED");
        assert_eq!(err.tx_signature, Some(sig().to_string()));
    }
}

/// TP/SL must be built only from conditional orders: every placement path
/// emits `place_position_conditional_order` or
/// `place_limit_order_with_conditionals`, cancellation emits
/// `cancel_conditional_order`, and no path emits the deprecated legacy
/// stop-loss instructions.
#[cfg(test)]
mod conditional_tpsl_tests {
    use super::*;
    use phoenix_rise::api::{PhoenixMetadata, SubaccountState};
    use phoenix_rise::core::PhoenixTxBuilder;
    use phoenix_rise::ix::PhoenixInstruction as Pi;
    use phoenix_rise::math::SignedQuoteLots;

    const LEGACY: [Pi; 4] = [
        Pi::PlaceStopLoss,
        Pi::CancelStopLoss,
        Pi::ExecuteStopLoss,
        Pi::ForceCancelStopLoss,
    ];

    fn authority() -> Pubkey {
        Pubkey::new_from_array([7; 32])
    }

    fn metadata() -> PhoenixMetadata {
        crate::commands::trader_state::tests::metadata(false)
    }

    fn rpc() -> Arc<AsyncRpc> {
        // Never contacted: bracket tickets skip the account check.
        Arc::new(AsyncRpc::new("http://127.0.0.1:1".to_string()))
    }

    fn count(ixs: &[Ix], instruction: Pi) -> usize {
        ixs.iter()
            .filter(|ix| has_discriminant(ix, instruction))
            .count()
    }

    fn assert_no_legacy(ixs: &[Ix]) {
        for legacy in LEGACY {
            assert_eq!(count(ixs, legacy), 0, "legacy {legacy:?} emitted");
        }
    }

    /// Trader with a funded cross-margin subaccount and no isolated ones.
    fn trader_with_parent(parent_quote_lots: i64) -> Trader {
        let mut trader = Trader::new(TraderKey::new(authority()));
        trader.subaccounts.insert(
            0,
            SubaccountState {
                subaccount_index: 0,
                collateral: SignedQuoteLots::new(parent_quote_lots),
                ..Default::default()
            },
        );
        trader
    }

    fn tp_sl() -> Option<BracketLegOrders> {
        bracket_leg_orders(Some(60.0), Some(40.0))
    }

    #[tokio::test]
    async fn cross_market_order_tpsl_is_a_position_conditional() {
        let metadata = metadata();
        let builder = PhoenixTxBuilder::new(&metadata);
        let pda = TraderKey::derive_pda(&authority(), 0, 0);
        let ixs = cross_market_order_ixs(
            &builder,
            rpc(),
            authority(),
            pda,
            0,
            "SOL",
            Side::Bid,
            100,
            false,
            Some(50.25),
            sized_bracket_leg_orders(Some(60.0), Some(40.0), 100),
        )
        .await
        .unwrap();
        assert_eq!(count(&ixs, Pi::PlaceMarketOrder), 1);
        assert_eq!(count(&ixs, Pi::PlacePositionConditionalOrder), 1);
        assert_no_legacy(&ixs);
    }

    #[test]
    fn isolated_market_order_tpsl_is_a_position_conditional() {
        let metadata = metadata();
        let builder = PhoenixTxBuilder::new(&metadata);
        let trader = trader_with_parent(100_000_000);
        let bracket = sized_bracket_leg_orders(Some(60.0), Some(40.0), 100);
        let ixs = builder
            .build_isolated_market_order_with_params(
                &trader,
                "SOL",
                isolated_market_order_params(Side::Bid, 100, Some(5_025), None, false),
                bracket.as_ref(),
            )
            .unwrap();
        assert_eq!(count(&ixs, Pi::PlaceMarketOrder), 1);
        assert_eq!(count(&ixs, Pi::PlacePositionConditionalOrder), 1);
        assert_no_legacy(&ixs);
    }

    async fn isolated_limit(
        trader: &Trader,
        subaccount_index: Option<u8>,
        bracket: Option<BracketLegOrders>,
        collateral: Option<f64>,
    ) -> Result<(TraderKey, Vec<Ix>), VulcanError> {
        let metadata = metadata();
        let builder = PhoenixTxBuilder::new(&metadata);
        isolated_limit_order_ixs(
            &builder,
            &metadata,
            rpc(),
            trader,
            "SOL",
            IsolatedLimitRequest {
                side: Side::Bid,
                price: 50.0,
                num_base_lots: 100,
                reduce_only: true,
                collateral: isolated_collateral_flow(collateral).unwrap(),
                subaccount_index,
                bracket,
            },
        )
        .await
    }

    #[tokio::test]
    async fn auto_isolated_limit_order_attaches_conditional_tpsl() {
        // `build_isolated_limit_order` used to drop TP/SL entirely.
        let trader = trader_with_parent(100_000_000);
        let (sub_key, ixs) = isolated_limit(&trader, None, tp_sl(), Some(10.0))
            .await
            .unwrap();
        assert_eq!(sub_key.subaccount_index, 1);
        assert_eq!(count(&ixs, Pi::RegisterTrader), 1);
        assert_eq!(count(&ixs, Pi::TransferCollateral), 1);
        assert_eq!(count(&ixs, Pi::PlaceLimitOrderWithConditionals), 1);
        assert_eq!(count(&ixs, Pi::PlaceLimitOrder), 0);
        assert_no_legacy(&ixs);
    }

    #[tokio::test]
    async fn explicit_subaccount_limit_order_attaches_conditional_tpsl() {
        let trader = trader_with_parent(100_000_000);
        let (sub_key, ixs) = isolated_limit(&trader, Some(5), tp_sl(), Some(10.0))
            .await
            .unwrap();
        assert_eq!(sub_key.subaccount_index, 5);
        assert_eq!(sub_key.pda(), TraderKey::derive_pda(&authority(), 0, 5));
        assert_eq!(count(&ixs, Pi::RegisterTrader), 1);
        assert_eq!(count(&ixs, Pi::TransferCollateral), 1);
        assert_eq!(count(&ixs, Pi::PlaceLimitOrderWithConditionals), 1);
        assert_eq!(count(&ixs, Pi::PlaceLimitOrder), 0);
        assert_no_legacy(&ixs);
    }

    #[tokio::test]
    async fn explicit_subaccount_collateral_tops_up_only_the_shortfall() {
        let mut trader = trader_with_parent(100_000_000);
        trader.subaccounts.insert(
            5,
            SubaccountState {
                subaccount_index: 5,
                collateral: SignedQuoteLots::new(10_000_000),
                ..Default::default()
            },
        );
        // Already holds the 10 USDC target: no transfer, matching the SDK's
        // auto-subaccount semantics.
        let (_, ixs) = isolated_limit(&trader, Some(5), None, Some(10.0))
            .await
            .unwrap();
        assert_eq!(count(&ixs, Pi::TransferCollateral), 0);
        assert_eq!(count(&ixs, Pi::RegisterTrader), 0);
        assert_eq!(count(&ixs, Pi::PlaceLimitOrder), 1);
    }

    #[tokio::test]
    async fn explicit_subaccount_rejects_insufficient_parent_collateral() {
        let trader = trader_with_parent(1_000_000);
        let err = isolated_limit(&trader, Some(5), None, Some(10.0))
            .await
            .unwrap_err();
        assert_eq!(err.code, "INSUFFICIENT_PARENT_COLLATERAL");
        let err = isolated_limit(&trader, Some(0), None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code, "INVALID_SUBACCOUNT_INDEX");
    }

    #[tokio::test]
    async fn multi_limit_with_tpsl_uses_conditionals_per_leg() {
        let metadata = metadata();
        let builder = PhoenixTxBuilder::new(&metadata);
        let pda = TraderKey::derive_pda(&authority(), 0, 0);
        let leg = |price: f64, tp: Option<f64>, sl: Option<f64>| MultiLimitLeg {
            price,
            size_lots: 10,
            tp,
            sl,
        };
        let ixs = multi_limit_order_ixs(
            &builder,
            rpc(),
            authority(),
            pda,
            "SOL",
            &[leg(49.0, Some(60.0), Some(40.0)), leg(48.0, None, None)],
            &[],
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(count(&ixs, Pi::PlaceLimitOrderWithConditionals), 1);
        assert_eq!(count(&ixs, Pi::PlaceLimitOrder), 1);
        assert_no_legacy(&ixs);

        let ixs = multi_limit_order_ixs(
            &builder,
            rpc(),
            authority(),
            pda,
            "SOL",
            &[leg(49.0, None, None)],
            &[leg(51.0, None, None)],
            true,
            true,
        )
        .await
        .unwrap();
        assert_eq!(count(&ixs, Pi::PlaceMultiLimitOrderV2), 1);
        assert_eq!(count(&ixs, Pi::PlaceMultiLimitOrder), 0);
    }

    #[test]
    fn set_tpsl_levels_are_position_conditionals() {
        let metadata = metadata();
        let builder = PhoenixTxBuilder::new(&metadata);
        let pda = TraderKey::derive_pda(&authority(), 0, 0);
        let level = |price: f64, size_lots: u64| TpSlLevelOut { price, size_lots };
        let ixs = position_tpsl_ixs(
            &builder,
            authority(),
            pda,
            "SOL",
            Side::Bid,
            &[level(60.0, 5), level(65.0, 5)],
            &[level(40.0, 10)],
        )
        .unwrap();
        assert_eq!(count(&ixs, Pi::PlacePositionConditionalOrder), 3);
        assert_eq!(ixs.len(), 3);
        assert_no_legacy(&ixs);
    }

    fn trigger(
        kind: crate::commands::conditional_orders::TriggerKind,
        id: &str,
    ) -> crate::commands::conditional_orders::ConditionalTriggerView {
        crate::commands::conditional_orders::ConditionalTriggerView {
            subaccount_index: 0,
            symbol: "SOL".to_string(),
            kind,
            trigger_price: 60.0,
            size_tokens: 1.0,
            side: phoenix_rise::accounts::owned::StopLossTradeSide::Ask,
            order_id: id.to_string(),
        }
    }

    #[test]
    fn cancel_tpsl_emits_conditional_cancels_only() {
        use crate::commands::conditional_orders::TriggerKind;
        let metadata = metadata();
        let market = metadata.get_market("SOL").unwrap();
        let pda = TraderKey::derive_pda(&authority(), 0, 0);
        let triggers = [
            trigger(TriggerKind::TakeProfit, "ctp-1-1-gt"),
            trigger(TriggerKind::StopLoss, "csl-1-1-lt"),
            trigger(TriggerKind::StopLoss, "csl-1-3-lt"),
        ];
        let ixs = api_conditional_cancel_ixs(
            authority(),
            pda,
            market,
            &triggers,
            "SOL",
            TpSlCancelSelection {
                cancel_tp: true,
                cancel_sl: true,
                is_long: true,
            },
        )
        .unwrap()
        .unwrap();
        // Index 1 carries both legs in one cancel; index 3 its own.
        assert_eq!(ixs.len(), 2);
        assert_eq!(count(&ixs, Pi::CancelConditionalOrder), 2);
        assert_no_legacy(&ixs);
    }

    #[test]
    fn unparseable_trigger_ids_defer_to_collection_decode() {
        use crate::commands::conditional_orders::TriggerKind;
        let metadata = metadata();
        let market = metadata.get_market("SOL").unwrap();
        let triggers = [trigger(TriggerKind::TakeProfit, "state:SOL:tp:60")];
        let out = api_conditional_cancel_ixs(
            authority(),
            Pubkey::new_unique(),
            market,
            &triggers,
            "SOL",
            TpSlCancelSelection {
                cancel_tp: true,
                cancel_sl: false,
                is_long: true,
            },
        )
        .unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn short_positions_swap_trigger_directions() {
        let long = TpSlCancelSelection {
            cancel_tp: true,
            cancel_sl: false,
            is_long: true,
        };
        assert_eq!(long.directions(), (true, false));
        let short = TpSlCancelSelection {
            is_long: false,
            ..long
        };
        assert_eq!(short.directions(), (false, true));
    }
}

/// Cancelling resting orders reads only the raw trader-state snapshot, so a
/// price-hydration outage cannot block it, and batch cancels keep partial
/// results.
#[cfg(test)]
mod cancel_tests {
    use super::*;
    use crate::commands::trader_state::tests::state_from_json;
    use phoenix_rise::core::PhoenixTxBuilder;
    use phoenix_rise::ix::PhoenixInstruction as Pi;

    fn orders_json(symbol: &str, ids: &[(&str, &str)]) -> String {
        let rows: Vec<String> = ids
            .iter()
            .map(|(id, status)| {
                format!(
                    r#"{{"orderSequenceNumber":"{id}","side":"bid","orderType":"limit",
                    "priceTicks":"4900","priceUsd":"49","sizeRemainingLots":"5","initialSizeLots":"5",
                    "reduceOnly":false,"status":"{status}"}}"#
                )
            })
            .collect();
        format!(r#"{{"symbol":"{symbol}","orders":[{}]}}"#, rows.join(","))
    }

    fn state() -> crate::commands::trader_state::TraderStateResponse {
        state_from_json(&format!(
            r#"[{{"subaccountIndex":0,"sequence":1,"collateral":"0","orders":[{},{}]}},
               {{"subaccountIndex":2,"sequence":1,"collateral":"0","orders":[{}]}}]"#,
            orders_json("SOL", &[("11", "open"), ("12", "filled")]),
            orders_json("BTC", &[("21", "open")]),
            orders_json("SOL", &[("31", "open")]),
        ))
    }

    #[test]
    fn selection_uses_raw_snapshot_rows() {
        let selection = select_limit_orders_for_cancel(&state().snapshot, "SOL", None).unwrap();
        assert_eq!(selection.order_ids, vec!["11", "31"]);
        assert_eq!(
            selection
                .cancel_ids_by_subaccount
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert_eq!(
            symbols_with_open_orders(&state().snapshot),
            vec!["BTC", "SOL"]
        );
    }

    #[test]
    fn selection_rejects_unknown_or_closed_ids() {
        let ids = vec!["11".to_string(), "12".to_string()];
        let err = select_limit_orders_for_cancel(&state().snapshot, "SOL", Some(&ids)).unwrap_err();
        assert_eq!(err.code, "INVALID_ORDER_IDS");
        assert!(err.message.contains("12"));
    }

    #[test]
    fn cancel_all_targets_each_subaccount_with_orders() {
        let metadata = crate::commands::trader_state::tests::metadata(false);
        let builder = PhoenixTxBuilder::new(&metadata);
        let authority = Pubkey::new_from_array([7; 32]);
        let (ids, ixs) = cancel_all_ixs_for_symbol(&builder, authority, &state(), "SOL").unwrap();
        assert_eq!(ids, vec!["11", "31"]);
        assert_eq!(ixs.len(), 2);
        assert!(ixs.iter().all(|ix| has_discriminant(ix, Pi::CancelAll)));
        let child = TraderKey::derive_pda(&authority, 0, 2);
        assert!(ixs[1].accounts.iter().any(|meta| meta.pubkey == child));
    }

    fn cancelled(symbol: &str, ids: &[&str], sig: &str) -> CancelResult {
        CancelResult {
            symbol: symbol.to_string(),
            cancelled_ids: ids.iter().map(|s| s.to_string()).collect(),
            dry_run: false,
            tx_signature: Some(sig.to_string()),
            num_instructions: 1,
        }
    }

    #[test]
    fn batch_cancel_keeps_successes_after_a_failure() {
        // One failing market used to abort the batch with `?`, hiding the
        // signatures of markets already cancelled.
        let outcomes = vec![
            (
                "BTC".to_string(),
                Ok(cancelled("BTC", &["1", "2"], "sig-btc")),
            ),
            (
                "ETH".to_string(),
                Err(VulcanError::tx_failed(TX_STATUS_UNKNOWN, "timeout")
                    .with_tx_signature("sig-eth")),
            ),
            ("SOL".to_string(), Ok(cancelled("SOL", &["3"], "sig-sol"))),
        ];
        let result = aggregate_cancel_results(outcomes, false);
        assert_eq!(result.per_market.len(), 2);
        assert_eq!(result.total_cancelled, 3);
        assert_eq!(result.markets_touched, 2);
        assert_eq!(result.failed.len(), 1);
        assert_eq!(result.failed[0].symbol, "ETH");
        assert_eq!(result.failed[0].code, TX_STATUS_UNKNOWN);
        assert_eq!(result.failed[0].tx_signature.as_deref(), Some("sig-eth"));
    }
}
