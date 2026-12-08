//! Account command execution.

use crate::cli::account::AccountCommand;
use crate::commands::trader_state::SpotCollateralBalance;
use crate::context::AppContext;
use crate::error::VulcanError;
use crate::output::{render_success, TableRenderable};
use crate::wallet::ResolvedSigner;
use base64::Engine as _;
use phoenix_rise::accounts::owned::Permission;
use phoenix_rise::accounts::permission::TRADER_ONBOARDING_PERMISSION;
use phoenix_rise::api::{
    fetch_referral_activation_trader_status, ActivateReferralTxRequest, ApiInstructionResponse,
    BuildRegisterIxsRequest, BuildRegisterIxsResponse, ReferralActivationTraderStatus,
    SendRegisterIxsRequest, TraderKey,
};
use phoenix_rise::ix::onboard_trader_delegated::{
    create_onboard_trader_delegated_ix, OnboardTraderDelegatedParams,
};
use phoenix_rise::ix::register_trader::{create_register_trader_ix, RegisterTraderParams};
use serde::Serialize;
use solana_keychain::SignTransactionResult;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::config::{
    RpcSimulateTransactionAccountsConfig, RpcSimulateTransactionConfig,
};
use std::str::FromStr;

/// Default and maximum `max_positions` for the cross-margin trader account.
pub const CROSS_MARGIN_MAX_POSITIONS: u32 = 128;
/// Smallest `max_positions` Phoenix onboarding accepts.
pub const MIN_ONBOARDING_MAX_POSITIONS: u32 = 32;
const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
const TRADER_HEADER_LEN: usize = 224;
const TRADER_POSITION_MAP_PREFIX_LEN: usize = 16;
const TRADER_POSITION_ENTRY_LEN: usize = 40;

// ── Result types ────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct RegisterResult {
    pub authority: String,
    pub trader_pda: String,
    pub dry_run: bool,
    pub tx_signature: Option<String>,
    /// Wallet that pays transaction fees and trader-account rent, when it
    /// differs from what `authority` implies (registration only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_payer: Option<String>,
    /// `builder` (no referral code), `referral`, or `already_registered`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub onboarding_flow: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_positions: Option<u32>,
}

/// Options for registering the default cross-margin trader account.
#[derive(Debug, Clone, Default)]
pub struct RegisterOptions {
    /// Use `/v1/referral/activate-tx` with this code. When absent, register
    /// through builder onboarding (`build-register-ixs` / `send-register-ixs`).
    pub referral_code: Option<String>,
    /// 32..=128; defaults to 128.
    pub max_positions: Option<u32>,
    /// Trader authority to register; defaults to the active wallet. May be an
    /// off-curve address such as a PDA, with the wallet paying fees and rent.
    pub trader_authority: Option<String>,
}

/// Validate `--max-positions`, defaulting to 128.
pub fn validate_max_positions(max_positions: Option<u32>) -> Result<u32, VulcanError> {
    let value = max_positions.unwrap_or(CROSS_MARGIN_MAX_POSITIONS);
    if !(MIN_ONBOARDING_MAX_POSITIONS..=CROSS_MARGIN_MAX_POSITIONS).contains(&value) {
        return Err(VulcanError::validation(
            "INVALID_MAX_POSITIONS",
            format!(
                "max_positions must be between {MIN_ONBOARDING_MAX_POSITIONS} and {CROSS_MARGIN_MAX_POSITIONS}, got {value}"
            ),
        ));
    }
    Ok(value)
}

pub(crate) async fn trader_onboarding_status(
    ctx: &AppContext,
    authority: &Pubkey,
) -> Result<ReferralActivationTraderStatus, VulcanError> {
    let trader = TraderKey::new(*authority);
    let rpc_client = ctx.rpc_client_async();
    fetch_referral_activation_trader_status(&rpc_client, &trader.pda())
        .await
        .map_err(|e| VulcanError::network("TRADER_STATUS_FAILED", e.to_string()))
}

fn trader_account_size(max_positions: u32) -> Result<usize, VulcanError> {
    let position_entries_len = TRADER_POSITION_ENTRY_LEN
        .checked_mul(max_positions as usize)
        .ok_or_else(|| {
            VulcanError::validation(
                "TRADER_ACCOUNT_SIZE_OVERFLOW",
                "Trader account position map size overflowed",
            )
        })?;
    TRADER_HEADER_LEN
        .checked_add(TRADER_POSITION_MAP_PREFIX_LEN)
        .and_then(|prefix_len| prefix_len.checked_add(position_entries_len))
        .ok_or_else(|| {
            VulcanError::validation(
                "TRADER_ACCOUNT_SIZE_OVERFLOW",
                "Trader account size overflowed",
            )
        })
}

fn format_sol_lamports(lamports: u64) -> String {
    let whole = lamports / LAMPORTS_PER_SOL;
    let fractional = lamports % LAMPORTS_PER_SOL;
    let mut value = format!("{whole}.{fractional:09}");
    while value.contains('.') && value.ends_with('0') {
        value.pop();
    }
    if value.ends_with('.') {
        value.push('0');
    }
    value
}

async fn ensure_sol_for_cross_trader_rent(
    ctx: &AppContext,
    payer: Pubkey,
    max_positions: u32,
) -> Result<u64, VulcanError> {
    let account_size = trader_account_size(max_positions)?;
    let rpc = ctx.rpc_client_async();
    let required_lamports = rpc
        .get_minimum_balance_for_rent_exemption(account_size)
        .await
        .map_err(|e| VulcanError::network("REGISTRATION_RENT_FETCH_FAILED", e.to_string()))?;
    let balance_lamports = rpc
        .get_balance(&payer)
        .await
        .map_err(|e| VulcanError::network("RPC_BALANCE_FAILED", e.to_string()))?;

    if balance_lamports < required_lamports {
        return Err(VulcanError::validation(
            "INSUFFICIENT_SOL_FOR_REGISTRATION",
            format!(
                "Wallet {payer} has {} SOL, but registering the cross-margin trader account needs at least {} SOL for rent exemption ({} bytes). Fund the wallet with SOL and retry.",
                format_sol_lamports(balance_lamports),
                format_sol_lamports(required_lamports),
                account_size,
            ),
        ));
    }

    Ok(required_lamports)
}

/// Generous ceiling for base transaction signature fees (2 signers = 10,000 lamports).
const MAX_ONBOARDING_BASE_FEE_LAMPORTS: u64 = 100_000;

fn validate_onboarding_simulation_charge(
    pre_balance: u64,
    post_lamports: Option<u64>,
    expected_rent_lamports: u64,
) -> Result<(), VulcanError> {
    let post_balance = post_lamports.ok_or_else(|| {
        VulcanError::tx_failed(
            "REGISTRATION_SIMULATION_CHARGE_EXCEEDED",
            "Registration simulation did not return post-simulation fee payer balance; refusing to sign.",
        )
    })?;
    let charged = pre_balance.saturating_sub(post_balance);
    let max_allowed = expected_rent_lamports
        .saturating_add(MAX_ONBOARDING_PRIORITY_FEE_LAMPORTS as u64)
        .saturating_add(MAX_ONBOARDING_BASE_FEE_LAMPORTS);
    if charged > max_allowed {
        return Err(VulcanError::tx_failed(
            "REGISTRATION_SIMULATION_CHARGE_EXCEEDED",
            format!(
                "Registration simulation charged payer {} SOL ({charged} lamports), exceeding maximum allowed {} SOL ({max_allowed} lamports: rent {expected_rent_lamports} + fees); refusing to sign.",
                format_sol_lamports(charged),
                format_sol_lamports(max_allowed),
            ),
        ));
    }
    Ok(())
}

/// Defense-in-depth check on simulation logs: every top-level (`invoke [1]`)
/// program invocation must be either Phoenix or ComputeBudget.
fn validate_onboarding_simulation_logs(logs: &[String]) -> Result<(), VulcanError> {
    let phoenix_id = phoenix_rise::ix::PHOENIX_PROGRAM_ID.to_string();
    let compute_budget_id = solana_compute_budget_interface::id().to_string();
    for line in logs {
        if let Some(rest) = line.strip_prefix("Program ") {
            if let Some(program_id) = rest.strip_suffix(" invoke [1]") {
                if program_id != phoenix_id && program_id != compute_budget_id {
                    return Err(VulcanError::tx_failed(
                        "REGISTRATION_SIMULATION_UNEXPECTED_PROGRAM",
                        format!(
                            "Registration simulation invoked unexpected top-level program {program_id}; refusing to sign."
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

async fn simulate_onboarding_transaction(
    ctx: &AppContext,
    ixs: &[solana_sdk::instruction::Instruction],
    fee_payer: Pubkey,
    expected_rent_lamports: u64,
) -> Result<(), VulcanError> {
    let rpc = ctx.rpc_client_async();
    let pre_balance = rpc
        .get_balance(&fee_payer)
        .await
        .map_err(|e| VulcanError::network("RPC_BALANCE_FAILED", e.to_string()))?;
    let tx = solana_sdk::transaction::Transaction::new_with_payer(ixs, Some(&fee_payer));
    let result = rpc
        .simulate_transaction_with_config(
            &tx,
            RpcSimulateTransactionConfig {
                sig_verify: false,
                replace_recent_blockhash: true,
                commitment: Some(solana_commitment_config::CommitmentConfig::confirmed()),
                accounts: Some(RpcSimulateTransactionAccountsConfig {
                    encoding: None,
                    addresses: vec![fee_payer.to_string()],
                }),
                ..RpcSimulateTransactionConfig::default()
            },
        )
        .await
        .map_err(|e| VulcanError::network("REGISTRATION_SIMULATION_RPC_FAILED", e.to_string()))?;

    let all_logs = result.value.logs.unwrap_or_default();
    if let Some(err) = result.value.err {
        let logs = all_logs
            .into_iter()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>();
        let logs = if logs.is_empty() {
            String::new()
        } else {
            format!(" Logs: {}", logs.join(" | "))
        };
        return Err(VulcanError::tx_failed(
            "REGISTRATION_SIMULATION_FAILED",
            format!(
                "Registration transaction simulation failed for payer {fee_payer}: {err:?}.{logs}"
            ),
        ));
    }

    validate_onboarding_simulation_logs(&all_logs)?;
    let post_lamports = result
        .value
        .accounts
        .as_ref()
        .and_then(|accounts| accounts.first())
        .and_then(|acct| acct.as_ref())
        .map(|acct| acct.lamports);
    validate_onboarding_simulation_charge(pre_balance, post_lamports, expected_rent_lamports)?;

    Ok(())
}

impl TableRenderable for RegisterResult {
    fn render_table(&self) {
        if self.dry_run {
            println!("[DRY RUN] Would register trader account:");
        } else {
            println!("Trader account registered:");
        }
        println!("  Authority: {}", self.authority);
        println!("  Trader PDA: {}", self.trader_pda);
        if let Some(sig) = &self.tx_signature {
            println!("  Tx: {}", sig);
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AccountInfoResult {
    pub authority: String,
    pub trader_key: String,
    pub pda_index: u8,
    pub subaccount_index: u8,
    pub state: String,
    pub collateral_balance: String,
    pub portfolio_value: String,
    pub risk_state: String,
    pub risk_tier: String,
    pub num_positions: usize,
    pub num_open_orders: usize,
    pub max_positions: u64,
    /// Spot collateral (such as native SOL) held alongside USDC.
    pub spot_collaterals: Vec<SpotCollateralBalance>,
}

impl TableRenderable for AccountInfoResult {
    fn render_table(&self) {
        println!("Account Info:");
        println!("  Authority: {}", self.authority);
        println!("  Trader key: {}", self.trader_key);
        println!("  PDA index: {}", self.pda_index);
        println!("  Subaccount index: {}", self.subaccount_index);
        println!("  State: {}", self.state);
        println!("  Collateral: {}", self.collateral_balance);
        println!("  Portfolio value: {}", self.portfolio_value);
        println!("  Risk state: {}", self.risk_state);
        println!("  Risk tier: {}", self.risk_tier);
        println!("  Positions: {}/{}", self.num_positions, self.max_positions);
        println!("  Open orders: {}", self.num_open_orders);
        crate::commands::margin::render_spot_collaterals(&self.spot_collaterals);
    }
}

#[derive(Debug, Serialize)]
pub struct SubaccountListResult {
    pub authority: String,
    pub subaccounts: Vec<SubaccountInfo>,
}

#[derive(Debug, Serialize)]
pub struct SubaccountInfo {
    pub trader_key: String,
    pub pda_index: u8,
    pub subaccount_index: u8,
    pub state: String,
    pub collateral_balance: String,
    pub num_positions: usize,
    pub margin_type: String,
    /// Spot collateral (such as native SOL) held alongside USDC.
    pub spot_collaterals: Vec<SpotCollateralBalance>,
}

impl TableRenderable for SubaccountListResult {
    fn render_table(&self) {
        if self.subaccounts.is_empty() {
            println!("No subaccounts found.");
            return;
        }
        let rows: Vec<Vec<String>> = self
            .subaccounts
            .iter()
            .map(|s| {
                vec![
                    format!("{}", s.subaccount_index),
                    s.margin_type.clone(),
                    s.state.clone(),
                    s.collateral_balance.clone(),
                    s.num_positions.to_string(),
                ]
            })
            .collect();
        crate::output::table::render_table(
            &["Subaccount", "Type", "State", "Collateral", "Positions"],
            rows,
        );
    }
}

// ── Helpers ─────────────────────────────────────────────────────────────

fn resolve_authority(ctx: &AppContext) -> Result<(String, Pubkey), VulcanError> {
    crate::commands::trade::resolve_authority_name(ctx)
}

// ── Execution ───────────────────────────────────────────────────────────

pub async fn execute(ctx: &AppContext, cmd: AccountCommand) -> Result<(), VulcanError> {
    match cmd {
        AccountCommand::Register {
            referral_code,
            max_positions,
            trader_authority,
        } => {
            let (wallet_name, authority) = resolve_authority(ctx)?;
            let options = RegisterOptions {
                referral_code,
                max_positions,
                trader_authority,
            };
            let result = register_authority(ctx, &wallet_name, authority, options).await?;

            render_success(ctx.output_format, &result, serde_json::Value::Null);
            Ok(())
        }

        AccountCommand::Info => {
            let (_, authority) = resolve_authority(ctx)?;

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

            let result = AccountInfoResult {
                authority: trader.authority.clone(),
                trader_key: trader.trader_key.clone(),
                pda_index: trader.trader_pda_index,
                subaccount_index: trader.trader_subaccount_index,
                state: trader.state.clone(),
                collateral_balance: trader.collateral_balance.ui.clone(),
                portfolio_value: trader.portfolio_value.ui.clone(),
                risk_state: trader.risk_state.clone(),
                risk_tier: trader.risk_tier.clone(),
                num_positions: trader.positions.len(),
                num_open_orders: trader.num_open_limit_orders + trader.num_open_conditional_orders,
                max_positions: trader.max_positions,
                spot_collaterals: trader.spot_collaterals.clone(),
            };

            render_success(ctx.output_format, &result, serde_json::Value::Null);
            Ok(())
        }

        AccountCommand::Subaccounts => {
            let (_, authority) = resolve_authority(ctx)?;

            let traders =
                crate::commands::trader_state::fetch_computed_trader_views(ctx, &authority).await?;

            let subaccounts: Vec<SubaccountInfo> = traders
                .iter()
                .map(|t| SubaccountInfo {
                    trader_key: t.trader_key.clone(),
                    pda_index: t.trader_pda_index,
                    subaccount_index: t.trader_subaccount_index,
                    state: t.state.clone(),
                    collateral_balance: t.collateral_balance.ui.clone(),
                    num_positions: t.positions.len(),
                    margin_type: if t.trader_subaccount_index == 0 {
                        "Cross".to_string()
                    } else {
                        "Isolated".to_string()
                    },
                    spot_collaterals: t.spot_collaterals.clone(),
                })
                .collect();

            let result = SubaccountListResult {
                authority: authority.to_string(),
                subaccounts,
            };

            render_success(ctx.output_format, &result, serde_json::Value::Null);
            Ok(())
        }

        AccountCommand::CreateSubaccount {
            pda_index,
            subaccount_index,
        } => {
            if subaccount_index == 0 {
                return Err(VulcanError::validation(
                    "INVALID_SUBACCOUNT",
                    "Subaccount index 0 is reserved for cross-margin. Use 1+ for isolated.",
                ));
            }

            let (wallet_name, authority) = resolve_authority(ctx)?;
            let builder = ctx.tx_builder().await?;

            let state = crate::commands::trader_state::try_fetch_trader_state_snapshot(
                ctx, &authority, pda_index,
            )
            .await?;
            let state = state.ok_or_else(|| {
                VulcanError::api(
                    "NO_PARENT_TRADER_ACCOUNT",
                    "Register the cross-margin trader account before creating isolated subaccounts.",
                )
            })?;
            if !state.has_cross_margin_subaccount() {
                return Err(VulcanError::api(
                    "NO_PARENT_TRADER_ACCOUNT",
                    "Register the cross-margin trader account before creating isolated subaccounts.",
                ));
            }
            if state.find_subaccount(subaccount_index).is_some() {
                return Err(VulcanError::validation(
                    "SUBACCOUNT_EXISTS",
                    format!("Subaccount {} is already registered.", subaccount_index),
                ));
            }

            let mut ixs = builder
                .build_register_trader(authority, pda_index, subaccount_index)
                .map_err(|e| VulcanError::api("BUILD_REGISTER_FAILED", e.to_string()))?;
            let parent_pda = phoenix_rise::api::TraderKey::derive_pda(&authority, pda_index, 0);
            let child_pda =
                phoenix_rise::api::TraderKey::derive_pda(&authority, pda_index, subaccount_index);
            ixs.extend(
                builder
                    .build_sync_parent_to_child(authority, parent_pda, child_pda)
                    .map_err(|e| VulcanError::api("BUILD_SYNC_FAILED", e.to_string()))?,
            );

            let (wallet, _, _) =
                crate::commands::trade::resolve_wallet_and_pda(ctx, Some(&wallet_name)).await?;

            let sig = crate::commands::trade::send_or_dry_run(ctx, ixs, &wallet).await?;

            let trader_key =
                phoenix_rise::api::TraderKey::new_with_idx(authority, pda_index, subaccount_index);
            let result = RegisterResult {
                authority: authority.to_string(),
                trader_pda: trader_key.pda().to_string(),
                dry_run: ctx.dry_run,
                tx_signature: sig,
                fee_payer: None,
                onboarding_flow: None,
                max_positions: None,
            };

            render_success(ctx.output_format, &result, serde_json::Value::Null);
            Ok(())
        }
    }
}

// ── Inner functions for MCP ────────────────────────────────────────────

pub async fn execute_info_inner(ctx: &AppContext) -> Result<AccountInfoResult, VulcanError> {
    let (_, authority) = resolve_authority(ctx)?;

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

    Ok(AccountInfoResult {
        authority: trader.authority.clone(),
        trader_key: trader.trader_key.clone(),
        pda_index: trader.trader_pda_index,
        subaccount_index: trader.trader_subaccount_index,
        state: trader.state.clone(),
        collateral_balance: trader.collateral_balance.ui.clone(),
        portfolio_value: trader.portfolio_value.ui.clone(),
        risk_state: trader.risk_state.clone(),
        risk_tier: trader.risk_tier.clone(),
        num_positions: trader.positions.len(),
        num_open_orders: trader.num_open_limit_orders + trader.num_open_conditional_orders,
        max_positions: trader.max_positions,
        spot_collaterals: trader.spot_collaterals.clone(),
    })
}

pub async fn execute_register_inner(
    ctx: &AppContext,
    options: RegisterOptions,
) -> Result<RegisterResult, VulcanError> {
    let (wallet_name, authority) = resolve_authority(ctx)?;
    register_authority(ctx, &wallet_name, authority, options).await
}

pub async fn execute_register_wallet_inner(
    ctx: &AppContext,
    wallet_name: &str,
    options: RegisterOptions,
) -> Result<RegisterResult, VulcanError> {
    let wallet_file = ctx
        .wallet_store
        .load(wallet_name)
        .map_err(|e| VulcanError::auth("WALLET_NOT_FOUND", e.to_string()))?;
    let authority = Pubkey::from_str(&wallet_file.public_key)
        .map_err(|e| VulcanError::validation("INVALID_PUBKEY", e.to_string()))?;
    register_authority(ctx, wallet_name, authority, options).await
}

async fn sign_onboarding_transaction_for_api(
    ctx: &AppContext,
    wallet: &ResolvedSigner,
    ixs: Vec<solana_sdk::instruction::Instruction>,
    trader_onboarder: Pubkey,
    expected_rent_lamports: u64,
) -> Result<(String, String, Pubkey), VulcanError> {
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

    simulate_onboarding_transaction(ctx, &ixs, fee_payer, expected_rent_lamports).await?;

    let recent_blockhash = ctx
        .rpc_client()
        .get_latest_blockhash()
        .map_err(|e| VulcanError::network("BLOCKHASH_FAILED", e.to_string()))?;
    let mut tx = solana_sdk::transaction::Transaction::new_with_payer(&ixs, Some(&fee_payer));
    tx.message.recent_blockhash = recent_blockhash;
    let mut vtx = solana_sdk::transaction::VersionedTransaction::from(tx);

    let signed = signer
        .sign_transaction(&mut vtx)
        .await
        .map_err(|e| VulcanError::auth("TX_SIGN_FAILED", e.to_string()))?;
    if matches!(signed, SignTransactionResult::Partial(_)) {
        validate_partial_onboarding_signatures(&vtx, &trader_onboarder)?;
    }

    Ok((
        encode_versioned_transaction(&vtx)?,
        recent_blockhash.to_string(),
        fee_payer,
    ))
}

/// Base64 wire encoding of `tx` as a `VersionedTransaction` (legacy message),
/// the form the onboarding endpoints accept.
fn encode_versioned_transaction(
    versioned: &solana_sdk::transaction::VersionedTransaction,
) -> Result<String, VulcanError> {
    let bytes = bincode::serialize(versioned)
        .map_err(|e| VulcanError::internal("TX_SERIALIZE_FAILED", e.to_string()))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// The onboard instruction lists the API's trader onboarder as a required
/// signer; the API fills that slot server-side after submission, so a locally
/// partial signature is the expected state. Only a missing signature for any
/// other key is fatal.
fn validate_partial_onboarding_signatures(
    tx: &solana_sdk::transaction::VersionedTransaction,
    trader_onboarder: &Pubkey,
) -> Result<(), VulcanError> {
    let num_required = tx.message.header().num_required_signatures as usize;
    for (position, key) in tx
        .message
        .static_account_keys()
        .iter()
        .take(num_required)
        .enumerate()
    {
        let missing = tx
            .signatures
            .get(position)
            .is_none_or(|sig| *sig == solana_sdk::signature::Signature::default());
        if missing && key != trader_onboarder {
            return Err(VulcanError::auth(
                "PARTIAL_SIGNATURE",
                format!(
                    "Onboarding transaction is missing a signature for {key}, which is not the API trader onboarder {trader_onboarder}."
                ),
            ));
        }
    }
    Ok(())
}

fn parse_api_pubkey(value: &str, field: &str) -> Result<Pubkey, VulcanError> {
    Pubkey::from_str(value).map_err(|e| {
        VulcanError::api(
            "REGISTER_API_INVALID_PUBKEY",
            format!("Invalid {field} pubkey: {e}"),
        )
    })
}

fn parse_api_pubkey_list(values: &[String], field: &str) -> Result<Vec<Pubkey>, VulcanError> {
    values
        .iter()
        .map(|value| parse_api_pubkey(value, field))
        .collect()
}

async fn fetch_permission_account(
    ctx: &AppContext,
    permission_account: &Pubkey,
) -> Result<Permission, VulcanError> {
    let rpc = ctx.rpc_client_async();
    let account = rpc
        .get_account_with_commitment(permission_account, rpc.commitment())
        .await
        .map_err(|e| VulcanError::network("PERMISSION_FETCH_FAILED", e.to_string()))?
        .value
        .ok_or_else(|| {
            VulcanError::api(
                "PERMISSION_ACCOUNT_MISSING",
                format!("Permission account does not exist: {permission_account}"),
            )
        })?;
    Permission::try_from_account_bytes(&account.data)
        .map_err(|e| VulcanError::api("PERMISSION_DECODE_FAILED", e.to_string()))
}

fn validate_permission(
    permission: &Permission,
    expected_risk_authority: Pubkey,
    expected_onboarder: Pubkey,
) -> Result<(), VulcanError> {
    if permission.permission_authority != expected_risk_authority {
        return Err(VulcanError::api(
            "PERMISSION_AUTHORITY_MISMATCH",
            format!(
                "Permission authority mismatch: expected {expected_risk_authority}, got {}",
                permission.permission_authority
            ),
        ));
    }
    if permission.delegated_key != expected_onboarder {
        return Err(VulcanError::api(
            "PERMISSION_DELEGATE_MISMATCH",
            format!(
                "Permission delegated key mismatch: expected {expected_onboarder}, got {}",
                permission.delegated_key
            ),
        ));
    }
    if permission.permission & TRADER_ONBOARDING_PERMISSION != TRADER_ONBOARDING_PERMISSION {
        return Err(VulcanError::api(
            "PERMISSION_MISSING_ONBOARDING",
            "Permission account is missing trader-onboarding permission",
        ));
    }
    if permission.allowed_signer_actions == 0 {
        return Err(VulcanError::api(
            "PERMISSION_EXHAUSTED",
            "Permission account has no remaining signer actions",
        ));
    }
    Ok(())
}

async fn submit_referral_activation_tx(
    ctx: &AppContext,
    wallet_name: &str,
    authority: Pubkey,
    referral_code: String,
    status: ReferralActivationTraderStatus,
    max_positions: u32,
) -> Result<Option<String>, VulcanError> {
    let trader = TraderKey::new(authority);
    let (wallet, _, _) =
        crate::commands::trade::resolve_wallet_and_pda(ctx, Some(wallet_name)).await?;
    let permission_response = ctx
        .http_client
        .invite()
        .get_referral_activation_permission()
        .await
        .map_err(|e| VulcanError::api("REFERRAL_PERMISSION_FAILED", e.to_string()))?;
    let trader_onboarder =
        parse_api_pubkey(&permission_response.trader_onboarder, "trader_onboarder")?;
    let risk_authority = parse_api_pubkey(&permission_response.risk_authority, "risk_authority")?;
    let permission_account = parse_api_pubkey(
        &permission_response.permission_account,
        "permission_account",
    )?;
    let permission = fetch_permission_account(ctx, &permission_account).await?;
    validate_permission(&permission, risk_authority, trader_onboarder)?;

    let keys = ctx.metadata().await?.keys();
    let global_trader_index =
        parse_api_pubkey_list(&keys.global_trader_index, "global_trader_index")?;
    let active_trader_buffer =
        parse_api_pubkey_list(&keys.active_trader_buffer, "active_trader_buffer")?;

    let mut ixs = Vec::<solana_sdk::instruction::Instruction>::new();
    let expected_rent_lamports = if status.should_include_register_trader() {
        let rent = ensure_sol_for_cross_trader_rent(ctx, authority, max_positions).await?;

        let register_params = RegisterTraderParams::builder()
            .payer(authority)
            .trader(authority)
            .trader_account(trader.pda())
            .max_positions(u64::from(max_positions))
            .trader_pda_index(0)
            .subaccount_index(0)
            .build()
            .map_err(|e| VulcanError::api("BUILD_REGISTER_FAILED", e.to_string()))?;
        ixs.push(
            create_register_trader_ix(register_params)
                .map_err(|e| VulcanError::api("BUILD_REGISTER_FAILED", e.to_string()))?
                .into(),
        );
        rent
    } else {
        0
    };

    let onboard_params = OnboardTraderDelegatedParams::builder()
        .authority(trader_onboarder)
        .permission_account(permission_account)
        .trader_account(trader.pda())
        .global_trader_index(global_trader_index)
        .active_trader_buffer(active_trader_buffer)
        .build()
        .map_err(|e| VulcanError::api("BUILD_REFERRAL_ONBOARD_FAILED", e.to_string()))?;
    ixs.push(
        create_onboard_trader_delegated_ix(onboard_params)
            .map_err(|e| VulcanError::api("BUILD_REFERRAL_ONBOARD_FAILED", e.to_string()))?
            .into(),
    );

    let (transaction, recent_blockhash, _) = sign_onboarding_transaction_for_api(
        ctx,
        &wallet,
        ixs,
        trader_onboarder,
        expected_rent_lamports,
    )
    .await?;
    let response = ctx
        .http_client
        .invite()
        .activate_referral_tx(&ActivateReferralTxRequest {
            referral_code,
            trader_authority: authority.to_string(),
            trader_pda_index: Some(0),
            trader_subaccount_index: Some(0),
            recent_blockhash,
            transaction,
        })
        .await
        .map_err(|e| VulcanError::api("REFERRAL_ACTIVATE_TX_FAILED", e.to_string()))?;

    Ok(response.signature)
}

/// Convert API instructions from `build-register-ixs` into Solana instructions.
fn api_instructions_to_instructions(
    instructions: &[ApiInstructionResponse],
) -> Result<Vec<solana_sdk::instruction::Instruction>, VulcanError> {
    instructions
        .iter()
        .map(|ix| {
            Ok(solana_sdk::instruction::Instruction {
                program_id: parse_api_pubkey(&ix.program_id, "program_id")?,
                accounts: ix
                    .keys
                    .iter()
                    .map(|meta| {
                        Ok(solana_sdk::instruction::AccountMeta {
                            pubkey: parse_api_pubkey(&meta.pubkey, "account")?,
                            is_signer: meta.is_signer,
                            is_writable: meta.is_writable,
                        })
                    })
                    .collect::<Result<Vec<_>, VulcanError>>()?,
                data: ix.data.clone(),
            })
        })
        .collect()
}

/// Highest priority fee, in lamports, that `build-register-ixs` compute-budget
/// instructions may charge the fee payer.
const MAX_ONBOARDING_PRIORITY_FEE_LAMPORTS: u128 = 1_000_000;
/// Solana's per-transaction compute-unit ceiling, assumed when the API sets a
/// unit price without a unit limit.
const MAX_TRANSACTION_COMPUTE_UNITS: u128 = 1_400_000;

fn register_api_mismatch(message: impl Into<String>) -> VulcanError {
    VulcanError::api("REGISTER_API_MISMATCH", message)
}

/// Trusted inputs for checking `build-register-ixs` output. Everything here
/// comes from the request or from local exchange metadata, never from the
/// response being checked.
struct ExpectedRegisterIxs<'a> {
    trader_authority: Pubkey,
    fee_payer: Pubkey,
    max_positions: u32,
    global_trader_index: &'a [Pubkey],
    active_trader_buffer: &'a [Pubkey],
}

/// Accept only leading `SetComputeUnitLimit` / `SetComputeUnitPrice`
/// instructions, at most one of each, whose priority fee stays under
/// [`MAX_ONBOARDING_PRIORITY_FEE_LAMPORTS`]. Returns how many there are.
fn validate_compute_budget_prefix(
    ixs: &[solana_sdk::instruction::Instruction],
) -> Result<usize, VulcanError> {
    let mut unit_limit: Option<u32> = None;
    let mut unit_price: Option<u64> = None;
    let mut count = 0;
    for ix in ixs {
        if ix.program_id != solana_compute_budget_interface::ID {
            break;
        }
        if !ix.accounts.is_empty() {
            return Err(register_api_mismatch(
                "build-register-ixs returned a compute-budget instruction with accounts",
            ));
        }
        match ix.data.split_first() {
            Some((2, rest)) if unit_limit.is_none() => {
                let bytes: [u8; 4] = rest.try_into().map_err(|_| {
                    register_api_mismatch("Malformed SetComputeUnitLimit instruction")
                })?;
                unit_limit = Some(u32::from_le_bytes(bytes));
            }
            Some((3, rest)) if unit_price.is_none() => {
                let bytes: [u8; 8] = rest.try_into().map_err(|_| {
                    register_api_mismatch("Malformed SetComputeUnitPrice instruction")
                })?;
                unit_price = Some(u64::from_le_bytes(bytes));
            }
            _ => {
                return Err(register_api_mismatch(
                    "build-register-ixs returned an unexpected compute-budget instruction",
                ))
            }
        }
        count += 1;
    }
    if let Some(price) = unit_price {
        let units = unit_limit.map_or(MAX_TRANSACTION_COMPUTE_UNITS, u128::from);
        // Round up: the runtime charges a partial lamport as a whole one.
        let fee_lamports = (u128::from(price) * units).div_ceil(1_000_000);
        if fee_lamports > MAX_ONBOARDING_PRIORITY_FEE_LAMPORTS {
            return Err(register_api_mismatch(format!(
                "build-register-ixs requested a {fee_lamports}-lamport priority fee, above the {MAX_ONBOARDING_PRIORITY_FEE_LAMPORTS}-lamport limit"
            )));
        }
    }
    Ok(count)
}

/// The fee payer signs whatever the API returns, so every instruction must
/// equal one Vulcan builds itself with the Rise SDK for this request: optional
/// compute-budget instructions, `RegisterTrader` exactly when the API says the
/// trader needs registering, then `OnboardTraderDelegated` signed by a
/// distinct onboarder. Program IDs come from the SDK (`PHOENIX_PROGRAM_ID`),
/// never from API metadata.
fn validate_built_register_ixs(
    built: &BuildRegisterIxsResponse,
    ixs: &[solana_sdk::instruction::Instruction],
    expected: &ExpectedRegisterIxs<'_>,
) -> Result<Pubkey, VulcanError> {
    let fee_payer = expected.fee_payer;
    let trader_onboarder = parse_api_pubkey(&built.trader_onboarder, "trader_onboarder")?;
    if parse_api_pubkey(&built.tx_fee_payer, "tx_fee_payer")? != fee_payer {
        return Err(register_api_mismatch(format!(
            "build-register-ixs returned fee payer {}, expected {fee_payer}",
            built.tx_fee_payer
        )));
    }
    let expected_pda = TraderKey::new(expected.trader_authority).pda();
    if parse_api_pubkey(&built.trader_pda, "trader_pda")? != expected_pda {
        return Err(register_api_mismatch(format!(
            "build-register-ixs returned trader PDA {}, expected {expected_pda}",
            built.trader_pda
        )));
    }
    if trader_onboarder == fee_payer {
        return Err(register_api_mismatch(
            "The fee payer must not be the Phoenix trader onboarder",
        ));
    }
    if built.max_positions != expected.max_positions {
        return Err(register_api_mismatch(format!(
            "build-register-ixs returned max positions {}, expected {}",
            built.max_positions, expected.max_positions
        )));
    }

    let budget_count = validate_compute_budget_prefix(ixs)?;
    let mut phoenix_ixs = ixs[budget_count..].iter();

    if built.include_register_trader {
        let register = RegisterTraderParams::builder()
            .payer(fee_payer)
            .trader(expected.trader_authority)
            .trader_account(expected_pda)
            .max_positions(u64::from(expected.max_positions))
            .trader_pda_index(0)
            .subaccount_index(0)
            .build()
            .and_then(create_register_trader_ix)
            .map_err(|e| VulcanError::api("BUILD_REGISTER_FAILED", e.to_string()))?;
        let register: solana_sdk::instruction::Instruction = register.into();
        if phoenix_ixs.next() != Some(&register) {
            return Err(register_api_mismatch(
                "build-register-ixs RegisterTrader instruction does not match the requested payer, trader, trader PDA, and max positions",
            ));
        }
    }

    // The permission account is the one input taken from the response: it
    // belongs to the onboarder, and the checks below keep the fee payer out
    // of the instruction.
    let onboard_ix = phoenix_ixs.next().ok_or_else(|| {
        register_api_mismatch("build-register-ixs returned no OnboardTraderDelegated instruction")
    })?;
    let permission_account = onboard_ix
        .accounts
        .get(4)
        .map(|meta| meta.pubkey)
        .ok_or_else(|| register_api_mismatch("OnboardTraderDelegated is missing accounts"))?;
    if permission_account == fee_payer || permission_account == expected_pda {
        return Err(register_api_mismatch(
            "OnboardTraderDelegated permission account must not be the fee payer or trader PDA",
        ));
    }
    let onboard = OnboardTraderDelegatedParams::builder()
        .authority(trader_onboarder)
        .permission_account(permission_account)
        .trader_account(expected_pda)
        .global_trader_index(expected.global_trader_index.to_vec())
        .active_trader_buffer(expected.active_trader_buffer.to_vec())
        .build()
        .and_then(create_onboard_trader_delegated_ix)
        .map_err(|e| VulcanError::api("BUILD_REGISTER_FAILED", e.to_string()))?;
    let onboard: solana_sdk::instruction::Instruction = onboard.into();
    if *onboard_ix != onboard {
        return Err(register_api_mismatch(
            "build-register-ixs OnboardTraderDelegated instruction does not match the expected onboarder, trader PDA, and trader index accounts",
        ));
    }

    if let Some(extra) = phoenix_ixs.next() {
        return Err(VulcanError::api(
            "REGISTER_API_UNEXPECTED_INSTRUCTION",
            format!(
                "build-register-ixs returned an unexpected extra instruction for program {}",
                extra.program_id
            ),
        ));
    }
    Ok(trader_onboarder)
}

/// Register and onboard without a referral code: the API builds the
/// instructions, the active wallet signs as fee payer, and the API adds the
/// onboarder signature and submits. `trader_authority` never signs.
async fn submit_builder_onboarding_tx(
    ctx: &AppContext,
    wallet_name: &str,
    trader_authority: Pubkey,
    max_positions: u32,
) -> Result<String, VulcanError> {
    let (wallet, _, _) =
        crate::commands::trade::resolve_wallet_and_pda(ctx, Some(wallet_name)).await?;
    let fee_payer = wallet.authority;
    let built = ctx
        .http_client
        .exchange()
        .build_register_ixs(&BuildRegisterIxsRequest {
            trader_authority: trader_authority.to_string(),
            tx_fee_payer: fee_payer.to_string(),
            max_positions: Some(max_positions),
        })
        .await
        .map_err(|e| VulcanError::api("BUILD_REGISTER_IXS_FAILED", e.to_string()))?;
    let ixs = api_instructions_to_instructions(&built.instructions)?;
    let keys = ctx.metadata().await?.keys();
    let global_trader_index =
        parse_api_pubkey_list(&keys.global_trader_index, "global_trader_index")?;
    let active_trader_buffer =
        parse_api_pubkey_list(&keys.active_trader_buffer, "active_trader_buffer")?;
    let trader_onboarder = validate_built_register_ixs(
        &built,
        &ixs,
        &ExpectedRegisterIxs {
            trader_authority,
            fee_payer,
            max_positions,
            global_trader_index: &global_trader_index,
            active_trader_buffer: &active_trader_buffer,
        },
    )?;

    let expected_rent_lamports = if built.include_register_trader {
        ensure_sol_for_cross_trader_rent(ctx, fee_payer, built.max_positions).await?
    } else {
        0
    };

    let (transaction, _, _) = sign_onboarding_transaction_for_api(
        ctx,
        &wallet,
        ixs,
        trader_onboarder,
        expected_rent_lamports,
    )
    .await?;
    let response = ctx
        .http_client
        .exchange()
        .send_register_ixs(&SendRegisterIxsRequest {
            transaction,
            trader_authority: trader_authority.to_string(),
            tx_fee_payer: fee_payer.to_string(),
            max_positions: Some(max_positions),
            trader_pda_index: Some(0),
            trader_subaccount_index: Some(0),
        })
        .await
        .map_err(|e| VulcanError::api("SEND_REGISTER_IXS_FAILED", e.to_string()))?;
    Ok(response.signature)
}

fn parse_trader_authority(value: &str) -> Result<Pubkey, VulcanError> {
    Pubkey::from_str(value.trim()).map_err(|e| {
        VulcanError::validation(
            "INVALID_TRADER_AUTHORITY",
            format!("Invalid trader authority '{value}': {e}"),
        )
    })
}

async fn register_authority(
    ctx: &AppContext,
    wallet_name: &str,
    wallet_authority: Pubkey,
    options: RegisterOptions,
) -> Result<RegisterResult, VulcanError> {
    let max_positions = validate_max_positions(options.max_positions)?;
    let referral_code = options
        .referral_code
        .map(|code| code.trim().to_string())
        .filter(|code| !code.is_empty());
    let trader_authority = match options.trader_authority.as_deref() {
        Some(value) => parse_trader_authority(value)?,
        None => wallet_authority,
    };
    if referral_code.is_some() && trader_authority != wallet_authority {
        return Err(VulcanError::validation(
            "REFERRAL_REQUIRES_WALLET_AUTHORITY",
            "Referral activation needs the trader authority's signature, so --trader-authority must be the active wallet. Omit --referral-code to register another authority through builder onboarding.",
        ));
    }

    let status = trader_onboarding_status(ctx, &trader_authority).await?;
    let (flow, sig) = if matches!(status, ReferralActivationTraderStatus::Activated) {
        eprintln!("Trader account already registered and onboarded, skipping registration.");
        ("already_registered", None)
    } else if let Some(code) = referral_code {
        let sig = if ctx.dry_run {
            None
        } else {
            submit_referral_activation_tx(
                ctx,
                wallet_name,
                trader_authority,
                code,
                status,
                max_positions,
            )
            .await?
        };
        ("referral", sig)
    } else {
        let sig = if ctx.dry_run {
            None
        } else {
            Some(
                submit_builder_onboarding_tx(ctx, wallet_name, trader_authority, max_positions)
                    .await?,
            )
        };
        ("builder", sig)
    };

    let trader_key = TraderKey::new(trader_authority);
    Ok(RegisterResult {
        authority: trader_authority.to_string(),
        trader_pda: trader_key.pda().to_string(),
        dry_run: ctx.dry_run,
        tx_signature: sig,
        fee_payer: Some(wallet_authority.to_string()),
        onboarding_flow: Some(flow.to_string()),
        max_positions: Some(max_positions),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_sdk::signature::Signature;

    fn two_signer_onboarding_tx(
        authority: Pubkey,
        onboarder: Pubkey,
    ) -> solana_sdk::transaction::VersionedTransaction {
        let program_id = Pubkey::new_unique();
        let ix = solana_sdk::instruction::Instruction {
            program_id,
            accounts: vec![
                solana_sdk::instruction::AccountMeta::new(authority, true),
                solana_sdk::instruction::AccountMeta::new_readonly(onboarder, true),
            ],
            data: vec![],
        };
        solana_sdk::transaction::VersionedTransaction::from(
            solana_sdk::transaction::Transaction::new_with_payer(&[ix], Some(&authority)),
        )
    }

    #[test]
    fn partial_signature_missing_only_onboarder_is_accepted() {
        let authority = Pubkey::new_unique();
        let onboarder = Pubkey::new_unique();
        let mut tx = two_signer_onboarding_tx(authority, onboarder);
        tx.signatures = vec![Signature::from([1u8; 64]), Signature::default()];

        assert!(validate_partial_onboarding_signatures(&tx, &onboarder).is_ok());
    }

    #[test]
    fn partial_signature_missing_authority_is_rejected() {
        let authority = Pubkey::new_unique();
        let onboarder = Pubkey::new_unique();
        let mut tx = two_signer_onboarding_tx(authority, onboarder);
        tx.signatures = vec![Signature::default(), Signature::default()];

        let err = validate_partial_onboarding_signatures(&tx, &onboarder)
            .expect_err("missing authority signature must be rejected");
        assert!(err.to_string().contains(&authority.to_string()));
    }

    fn api_ix(program_id: Pubkey, signer: Pubkey, writable: Pubkey) -> ApiInstructionResponse {
        serde_json::from_value(serde_json::json!({
            "data": [1, 2, 3],
            "keys": [
                {"pubkey": signer.to_string(), "isSigner": true, "isWritable": false},
                {"pubkey": writable.to_string(), "isSigner": false, "isWritable": true},
            ],
            "programId": program_id.to_string(),
        }))
        .expect("API instruction fixture")
    }

    struct BuiltFixture {
        built: BuildRegisterIxsResponse,
        ixs: Vec<solana_sdk::instruction::Instruction>,
        authority: Pubkey,
        payer: Pubkey,
        onboarder: Pubkey,
        permission: Pubkey,
        global_trader_index: Vec<Pubkey>,
        active_trader_buffer: Vec<Pubkey>,
    }

    impl BuiltFixture {
        fn register_ix(&self, max_positions: u64) -> solana_sdk::instruction::Instruction {
            RegisterTraderParams::builder()
                .payer(self.payer)
                .trader(self.authority)
                .trader_account(TraderKey::new(self.authority).pda())
                .max_positions(max_positions)
                .trader_pda_index(0)
                .subaccount_index(0)
                .build()
                .and_then(create_register_trader_ix)
                .unwrap()
                .into()
        }

        fn onboard_ix(&self, authority: Pubkey) -> solana_sdk::instruction::Instruction {
            OnboardTraderDelegatedParams::builder()
                .authority(authority)
                .permission_account(self.permission)
                .trader_account(TraderKey::new(self.authority).pda())
                .global_trader_index(self.global_trader_index.clone())
                .active_trader_buffer(self.active_trader_buffer.clone())
                .build()
                .and_then(create_onboard_trader_delegated_ix)
                .unwrap()
                .into()
        }
    }

    /// What the onboarding API returns for a new trader: RegisterTrader paid by
    /// the fee payer, then OnboardTraderDelegated signed by the onboarder.
    fn built_fixture(authority: Pubkey) -> BuiltFixture {
        let payer = Pubkey::new_unique();
        let onboarder = Pubkey::new_unique();
        let mut f = BuiltFixture {
            built: BuildRegisterIxsResponse {
                instructions: vec![],
                trader_pda: TraderKey::new(authority).pda().to_string(),
                trader_onboarder: onboarder.to_string(),
                tx_fee_payer: payer.to_string(),
                max_positions: CROSS_MARGIN_MAX_POSITIONS,
                include_register_trader: true,
            },
            ixs: vec![],
            authority,
            payer,
            onboarder,
            permission: Pubkey::new_unique(),
            global_trader_index: vec![Pubkey::new_unique()],
            active_trader_buffer: vec![Pubkey::new_unique()],
        };
        f.ixs = vec![
            f.register_ix(u64::from(CROSS_MARGIN_MAX_POSITIONS)),
            f.onboard_ix(onboarder),
        ];
        f
    }

    fn validate(f: &BuiltFixture) -> Result<Pubkey, VulcanError> {
        validate_built_register_ixs(
            &f.built,
            &f.ixs,
            &ExpectedRegisterIxs {
                trader_authority: f.authority,
                fee_payer: f.payer,
                max_positions: CROSS_MARGIN_MAX_POSITIONS,
                global_trader_index: &f.global_trader_index,
                active_trader_buffer: &f.active_trader_buffer,
            },
        )
    }

    fn rejection_code(f: &BuiltFixture) -> String {
        validate(f)
            .expect_err("tampered instructions must be rejected")
            .code
    }

    #[test]
    fn api_instructions_keep_program_accounts_flags_and_data() {
        let program = Pubkey::new_unique();
        let signer = Pubkey::new_unique();
        let writable = Pubkey::new_unique();

        let ixs = api_instructions_to_instructions(&[api_ix(program, signer, writable)]).unwrap();

        assert_eq!(ixs.len(), 1);
        assert_eq!(ixs[0].program_id, program);
        assert_eq!(ixs[0].data, vec![1, 2, 3]);
        assert_eq!(
            ixs[0].accounts,
            vec![
                solana_sdk::instruction::AccountMeta::new_readonly(signer, true),
                solana_sdk::instruction::AccountMeta::new(writable, false),
            ]
        );
    }

    #[test]
    fn api_instruction_with_bad_pubkey_is_rejected() {
        let mut ix = api_ix(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        ix.program_id = "not-a-pubkey".to_string();

        assert!(api_instructions_to_instructions(&[ix]).is_err());
    }

    #[test]
    fn max_positions_defaults_to_cross_margin_and_enforces_range() {
        assert_eq!(validate_max_positions(None).unwrap(), 128);
        assert_eq!(validate_max_positions(Some(32)).unwrap(), 32);
        assert_eq!(validate_max_positions(Some(128)).unwrap(), 128);
        for invalid in [0, 31, 129] {
            let err = validate_max_positions(Some(invalid)).unwrap_err();
            assert_eq!(err.code, "INVALID_MAX_POSITIONS");
        }
    }

    #[test]
    fn built_register_ixs_for_requested_trader_and_payer_are_accepted() {
        let f = built_fixture(Pubkey::new_unique());

        assert_eq!(validate(&f).unwrap(), f.onboarder);
    }

    #[test]
    fn built_register_ixs_accept_an_off_curve_trader_authority() {
        let (pda_authority, _) = Pubkey::find_program_address(&[b"vault"], &Pubkey::new_unique());
        assert!(!pda_authority.is_on_curve());

        assert!(validate(&built_fixture(pda_authority)).is_ok());
    }

    #[test]
    fn built_register_ixs_for_registered_trader_need_only_onboard() {
        let mut f = built_fixture(Pubkey::new_unique());
        f.built.include_register_trader = false;
        f.ixs.remove(0);

        assert!(validate(&f).is_ok());
    }

    #[test]
    fn built_register_ixs_with_register_when_not_requested_are_rejected() {
        // The API said no registration is needed, so a RegisterTrader would
        // charge the fee payer rent the caller did not plan for.
        let mut f = built_fixture(Pubkey::new_unique());
        f.built.include_register_trader = false;

        assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
    }

    #[test]
    fn built_register_ixs_with_untrusted_program_id_are_rejected() {
        // Exchange metadata can name any program; only the SDK's Phoenix
        // program is trusted, so an identical instruction aimed elsewhere fails.
        let mut f = built_fixture(Pubkey::new_unique());
        f.ixs[1].program_id = Pubkey::new_unique();

        assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
    }

    #[test]
    fn built_register_ixs_with_extra_instruction_are_rejected() {
        let mut f = built_fixture(Pubkey::new_unique());
        let extra = f.ixs[1].clone();
        f.ixs.push(extra);

        assert_eq!(rejection_code(&f), "REGISTER_API_UNEXPECTED_INSTRUCTION");
    }

    #[test]
    fn built_register_ixs_with_wrong_discriminant_are_rejected() {
        let mut f = built_fixture(Pubkey::new_unique());
        f.ixs[0].data[0] ^= 0xff;

        assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
    }

    #[test]
    fn built_register_ixs_with_wrong_max_positions_are_rejected() {
        let mut in_instruction = built_fixture(Pubkey::new_unique());
        in_instruction.ixs[0] = in_instruction.register_ix(32);

        let mut in_response = built_fixture(Pubkey::new_unique());
        in_response.built.max_positions = 32;

        for f in [in_instruction, in_response] {
            assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
        }
    }

    #[test]
    fn built_register_ixs_with_wrong_trader_pda_in_instruction_are_rejected() {
        let mut in_register = built_fixture(Pubkey::new_unique());
        in_register.ixs[0].accounts[5].pubkey = Pubkey::new_unique();

        let mut in_onboard = built_fixture(Pubkey::new_unique());
        in_onboard.ixs[1].accounts[5].pubkey = Pubkey::new_unique();

        for f in [in_register, in_onboard] {
            assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
        }
    }

    #[test]
    fn built_register_ixs_with_unexpected_signer_are_rejected() {
        // The fee payer signs the transaction, so any instruction that names
        // it as the onboarder would run with the fee payer's authority.
        let mut payer_onboards = built_fixture(Pubkey::new_unique());
        payer_onboards.ixs[1] = payer_onboards.onboard_ix(payer_onboards.payer);

        let mut extra_signer = built_fixture(Pubkey::new_unique());
        extra_signer.ixs[0].accounts[4].is_signer = true;

        let mut payer_as_permission = built_fixture(Pubkey::new_unique());
        payer_as_permission.permission = payer_as_permission.payer;
        payer_as_permission.ixs[1] = payer_as_permission.onboard_ix(payer_as_permission.onboarder);

        for f in [payer_onboards, extra_signer, payer_as_permission] {
            assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
        }
    }

    #[test]
    fn built_register_ixs_with_unknown_trader_index_accounts_are_rejected() {
        let mut f = built_fixture(Pubkey::new_unique());
        let trusted = std::mem::replace(&mut f.global_trader_index, vec![Pubkey::new_unique()]);
        f.ixs[1] = f.onboard_ix(f.onboarder);
        f.global_trader_index = trusted;

        assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
    }

    #[test]
    fn built_register_ixs_allow_bounded_compute_budget() {
        let mut f = built_fixture(Pubkey::new_unique());
        f.ixs.splice(
            0..0,
            [
                solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_limit(
                    200_000,
                ),
                solana_compute_budget_interface::ComputeBudgetInstruction::set_compute_unit_price(
                    1_000,
                ),
            ],
        );

        assert!(validate(&f).is_ok());
    }

    #[test]
    fn built_register_ixs_with_excessive_or_misplaced_compute_budget_are_rejected() {
        use solana_compute_budget_interface::ComputeBudgetInstruction;

        // 1.4M CU at 1 SOL per CU would drain the fee payer through fees.
        let mut huge_price = built_fixture(Pubkey::new_unique());
        huge_price.ixs.insert(
            0,
            ComputeBudgetInstruction::set_compute_unit_price(u64::MAX),
        );

        let mut heap_frame = built_fixture(Pubkey::new_unique());
        heap_frame
            .ixs
            .insert(0, ComputeBudgetInstruction::request_heap_frame(256 * 1024));

        let mut trailing = built_fixture(Pubkey::new_unique());
        trailing
            .ixs
            .push(ComputeBudgetInstruction::set_compute_unit_limit(200_000));

        for f in [huge_price, heap_frame] {
            assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
        }
        assert_eq!(
            rejection_code(&trailing),
            "REGISTER_API_UNEXPECTED_INSTRUCTION"
        );
    }

    #[test]
    fn compute_budget_priority_fee_cap_rounds_up() {
        use solana_compute_budget_interface::ComputeBudgetInstruction;

        // One CU at `price` micro-lamports: exactly 1,000,000 lamports passes,
        // one micro-lamport more must not round down under the cap.
        let budget = |price: u64| {
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(1),
                ComputeBudgetInstruction::set_compute_unit_price(price),
            ]
        };

        assert_eq!(
            validate_compute_budget_prefix(&budget(1_000_000 * 1_000_000)).unwrap(),
            2
        );
        let err = validate_compute_budget_prefix(&budget(1_000_000 * 1_000_000 + 1)).unwrap_err();
        assert_eq!(err.code, "REGISTER_API_MISMATCH");
    }

    #[test]
    fn built_register_ixs_with_wrong_payer_pda_or_onboarder_are_rejected() {
        let mut wrong_payer = built_fixture(Pubkey::new_unique());
        wrong_payer.built.tx_fee_payer = Pubkey::new_unique().to_string();

        let mut wrong_pda = built_fixture(Pubkey::new_unique());
        wrong_pda.built.trader_pda = Pubkey::new_unique().to_string();

        let mut payer_is_onboarder = built_fixture(Pubkey::new_unique());
        payer_is_onboarder.built.trader_onboarder = payer_is_onboarder.payer.to_string();

        let mut empty = built_fixture(Pubkey::new_unique());
        empty.ixs.clear();

        for f in [wrong_payer, wrong_pda, payer_is_onboarder, empty] {
            assert_eq!(rejection_code(&f), "REGISTER_API_MISMATCH");
        }
    }

    #[test]
    fn partially_signed_tx_round_trips_as_versioned_transaction() {
        let authority = Pubkey::new_unique();
        let onboarder = Pubkey::new_unique();
        let mut tx = two_signer_onboarding_tx(authority, onboarder);
        tx.signatures = vec![Signature::from([1u8; 64]), Signature::default()];

        let encoded = encode_versioned_transaction(&tx).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let decoded: solana_sdk::transaction::VersionedTransaction =
            bincode::deserialize(&bytes).unwrap();

        assert_eq!(decoded.signatures, tx.signatures);
        assert_eq!(
            decoded.message.static_account_keys(),
            tx.message.static_account_keys()
        );
        assert!(matches!(
            decoded.message,
            solana_sdk::message::VersionedMessage::Legacy(_)
        ));
    }

    #[test]
    fn trader_account_size_matches_rise_layout() {
        assert_eq!(
            trader_account_size(CROSS_MARGIN_MAX_POSITIONS).expect("cross account size"),
            5_360
        );
        assert_eq!(trader_account_size(1).expect("isolated account size"), 280);
    }

    #[test]
    fn format_sol_lamports_trims_fractional_padding() {
        assert_eq!(format_sol_lamports(0), "0.0");
        assert_eq!(format_sol_lamports(1), "0.000000001");
        assert_eq!(format_sol_lamports(1_500_000_000), "1.5");
        assert_eq!(format_sol_lamports(2_000_000_000), "2.0");
    }

    #[test]
    fn onboarding_simulation_charge_allows_expected_rent_and_fees_and_rejects_drain() {
        let pre = 100_000_000u64;
        let rent = 38_000_000u64;
        // Exact rent + 10k base fee + 500k priority fee is within ceiling.
        assert!(
            validate_onboarding_simulation_charge(pre, Some(pre - rent - 510_000), rent).is_ok()
        );

        // Missing post-simulation account fails closed.
        let missing = validate_onboarding_simulation_charge(pre, None, rent).unwrap_err();
        assert_eq!(missing.code, "REGISTRATION_SIMULATION_CHARGE_EXCEEDED");

        // Extra drain of 5M lamports beyond rent + max fees is rejected.
        let drain = validate_onboarding_simulation_charge(
            pre,
            Some(
                pre - rent
                    - (MAX_ONBOARDING_PRIORITY_FEE_LAMPORTS as u64)
                    - MAX_ONBOARDING_BASE_FEE_LAMPORTS
                    - 1,
            ),
            rent,
        )
        .unwrap_err();
        assert_eq!(drain.code, "REGISTRATION_SIMULATION_CHARGE_EXCEEDED");
    }

    #[test]
    fn onboarding_simulation_logs_allow_phoenix_and_compute_budget_and_reject_foreign_invoke() {
        let phoenix = phoenix_rise::ix::PHOENIX_PROGRAM_ID.to_string();
        let cb = solana_compute_budget_interface::id().to_string();
        let ok_logs = vec![
            format!("Program {cb} invoke [1]"),
            format!("Program {cb} success"),
            format!("Program {phoenix} invoke [1]"),
            "Program 11111111111111111111111111111111 invoke [2]".to_string(),
            "Program 11111111111111111111111111111111 success".to_string(),
            format!("Program {phoenix} success"),
        ];
        assert!(validate_onboarding_simulation_logs(&ok_logs).is_ok());

        // Top-level System transfer appended by a compromised API is rejected.
        let mut bad_logs = ok_logs;
        bad_logs.push("Program 11111111111111111111111111111111 invoke [1]".to_string());
        let err = validate_onboarding_simulation_logs(&bad_logs).unwrap_err();
        assert_eq!(err.code, "REGISTRATION_SIMULATION_UNEXPECTED_PROGRAM");
    }
}
