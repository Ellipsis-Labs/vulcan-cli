//! Live-readiness pre-flight for strategy runners.
//!
//! Designed to fail fast *before* a run ID is allocated or a ledger is written.
//! Surfaces every blocker at once with a concrete remedy command for each, so an
//! agent reading the failure can act on it without guessing.

use crate::context::AppContext;
use crate::error::VulcanError;
use crate::output::TableRenderable;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WalletSource {
    /// MCP session wallet (pre-decrypted at server start).
    SessionWallet,
    /// `-w <name>` CLI flag.
    CliFlag,
    /// `VULCAN_WALLET_NAME` env var promoted into ctx.wallet_override.
    EnvVar,
    /// Default wallet from `vulcan wallet set-default`.
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PasswordSource {
    /// Available via MCP session wallet — no password prompt needed.
    SessionWallet,
    /// Provider-backed signer; credentials are provider-specific env vars.
    RemoteSigner,
    /// Read from VULCAN_WALLET_PASSWORD env var.
    EnvVar,
    /// Not available — would require interactive prompt the agent can't answer.
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct WalletInfo {
    pub name: String,
    pub address: String,
    pub signer_type: String,
    pub source: WalletSource,
}

#[derive(Debug, Clone, Serialize)]
pub struct Blocker {
    pub code: &'static str,
    pub message: String,
    pub remedy: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpTargetState {
    pub target: String,
    pub scope: String,
    pub configured: bool,
    pub dangerous_enabled: bool,
    pub password_env_present: bool,
    pub wallet_env_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveReadiness {
    pub wallet: Option<WalletInfo>,
    pub password_source: PasswordSource,
    pub api_authenticated: bool,
    pub trader_registered: bool,
    /// Quote (USDC) collateral only.
    pub collateral_usdc: Option<f64>,
    /// Collateral backing margin: USDC plus discounted spot collateral (such
    /// as native SOL) plus discounted uPnL and unsettled funding.
    pub effective_collateral_usd: Option<f64>,
    /// Effective collateral minus initial margin: room for new orders.
    pub free_margin_usd: Option<f64>,
    pub available_to_withdraw_usdc: Option<f64>,
    pub open_positions: u32,
    pub open_orders: u32,
    pub risk_state: Option<String>,
    /// Per-target MCP setup state — does any target have a working live config?
    pub mcp_targets: Vec<McpTargetState>,
    /// True if at least one MCP target has dangerous_enabled + password_env_present.
    /// When true, the agent should switch to MCP-mode rather than try CLI tricks.
    pub mcp_live_ready_target: Option<String>,
    pub blockers: Vec<Blocker>,
    /// Human-readable one-line verdict.
    pub verdict: String,
    /// True iff `blockers.is_empty()` — strategies can proceed to live execution.
    pub ready: bool,
}

impl TableRenderable for LiveReadiness {
    fn render_table(&self) {
        println!(
            "Live Readiness: {}",
            if self.ready { "READY" } else { "NOT READY" }
        );
        println!("─────────────────────────────────────────");
        if let Some(w) = &self.wallet {
            println!(
                "  Wallet:        {} ({})  [signer: {}, source: {:?}]",
                w.name, w.address, w.signer_type, w.source
            );
        } else {
            println!("  Wallet:        not resolved");
        }
        println!("  Password:      {:?}", self.password_source);
        println!("  API auth:      {}", self.api_authenticated);
        println!(
            "  Trader:        {}",
            if self.trader_registered {
                "registered"
            } else {
                "not registered"
            }
        );
        if let Some(v) = self.collateral_usdc {
            println!("  USDC collateral:      ${:.4}", v);
        }
        if let Some(v) = self.effective_collateral_usd {
            println!("  Effective collateral: ${:.4}", v);
        }
        if let Some(v) = self.free_margin_usd {
            println!("  Free margin:          ${:.4}", v);
        }
        if let Some(v) = self.available_to_withdraw_usdc {
            println!("  Withdrawable USDC:    ${:.4}", v);
        }
        println!(
            "  Positions / orders: {} / {}",
            self.open_positions, self.open_orders
        );
        if let Some(rs) = &self.risk_state {
            println!("  Risk state:    {}", rs);
        }
        println!("  Verdict:       {}", self.verdict);
        if !self.mcp_targets.is_empty() {
            println!();
            println!("MCP Targets");
            let rows: Vec<Vec<String>> = self
                .mcp_targets
                .iter()
                .map(|t| {
                    vec![
                        t.target.clone(),
                        t.scope.clone(),
                        bool_str(t.configured),
                        bool_str(t.dangerous_enabled),
                        bool_str(t.password_env_present),
                        t.wallet_env_name.clone().unwrap_or_else(|| "-".into()),
                    ]
                })
                .collect();
            crate::output::table::render_table(
                &[
                    "Target",
                    "Scope",
                    "Configured",
                    "Dangerous",
                    "Password env",
                    "Wallet env",
                ],
                rows,
            );
            if let Some(target) = &self.mcp_live_ready_target {
                println!(
                    "  Live signing is configured via MCP for target `{}`.",
                    target
                );
            }
        }
        if !self.blockers.is_empty() {
            println!();
            println!("Blockers ({}):", self.blockers.len());
            for b in &self.blockers {
                println!("  [{}] {}", b.code, b.message);
                println!("      remedy: {}", b.remedy);
            }
        }
    }
}

fn bool_str(b: bool) -> String {
    if b {
        "yes".into()
    } else {
        "no".into()
    }
}

impl LiveReadiness {
    /// Convert a NotReady readiness into a `VulcanError` with every blocker and remedy
    /// inlined in the message. Use this when a strategy refuses to launch.
    pub fn into_error(self) -> VulcanError {
        let wallet_line = self
            .wallet
            .as_ref()
            .map(|w| format!("Active wallet: {} ({})", w.name, w.address))
            .unwrap_or_else(|| "Active wallet: not resolved".to_string());
        let mut lines = vec![
            "Live strategy was not started and no ledger was created.".to_string(),
            wallet_line,
            format!("Verdict: {}", self.verdict),
            "Blockers:".to_string(),
        ];
        for b in &self.blockers {
            lines.push(format!("  • [{}] {}", b.code, b.message));
            lines.push(format!("      remedy: {}", b.remedy));
        }
        lines.push(
            "Run `vulcan strategy preflight -o json` to inspect this again without launching."
                .to_string(),
        );
        VulcanError::validation("LIVE_READINESS_FAILED", lines.join("\n"))
    }
}

/// Check whether the current context is ready to launch a live strategy run.
/// Read-only: makes API calls but does not allocate run IDs, write ledgers, or
/// submit transactions.
pub async fn check_live_readiness(ctx: &AppContext) -> LiveReadiness {
    let mut blockers = Vec::new();

    let wallet = resolve_wallet_info(ctx);
    if wallet.is_none() {
        blockers.push(Blocker {
            code: "NO_WALLET",
            message: "No wallet selected. Strategies need a wallet for live signing.".to_string(),
            remedy: "Pass `-w <name>`, set VULCAN_WALLET_NAME, or run `vulcan wallet set-default <NAME>`.".to_string(),
        });
    }

    let password_source = resolve_password_source(ctx);
    let mcp_targets = scan_mcp_targets();
    let mcp_live_ready_target = mcp_targets
        .iter()
        .find(|t| t.configured && t.dangerous_enabled && t.password_env_present)
        .map(|t| t.target.clone());

    if matches!(password_source, PasswordSource::Missing) {
        let remedy = if let Some(target) = &mcp_live_ready_target {
            format!(
                "MCP is already configured with the wallet password for target `{}`. \
                 This shell is running Vulcan in CLI mode, which does not inherit that password. \
                 SAFE remedy (preferred): restart your agent client so it talks to Vulcan through MCP — \
                 the existing MCP session will sign without prompting. \
                 ALTERNATE remedy: run the launch command yourself from a terminal where \
                 VULCAN_WALLET_PASSWORD is already exported. \
                 DO NOT scrape the password out of MCP config files — that is an unredacted-secret \
                 inspection and is forbidden by the runtime contract.",
                target
            )
        } else {
            "No MCP target has live signing configured. Either (a) install a dangerous MCP \
             server: `vulcan agent mcp install --target <claude|cursor|codex|agentskills> \
             --scope user --dangerous` (then restart the agent client), or (b) export \
             VULCAN_WALLET_PASSWORD before launching the CLI from your own shell. \
             Use `vulcan agent live-ready --target <…> --scope user -o json` to check status; \
             it does not install anything. DO NOT read password values from any config file."
                .to_string()
        };
        blockers.push(Blocker {
            code: "WALLET_PASSWORD_REQUIRED",
            message: "Wallet password is required for live signing. Non-interactive agent shells cannot answer prompts.".to_string(),
            remedy,
        });
    }

    if let Some(wallet) = &wallet {
        if let Ok(wallet_file) = ctx.wallet_store.load(&wallet.name) {
            let missing_env: Vec<String> = wallet_file
                .signer_config()
                .required_env_vars()
                .into_iter()
                .filter(|name| {
                    std::env::var(name)
                        .ok()
                        .filter(|value| !value.is_empty())
                        .is_none()
                })
                .collect();
            if !missing_env.is_empty() {
                blockers.push(Blocker {
                    code: "SIGNER_SECRET_ENV_MISSING",
                    message: format!(
                        "Signer '{}' is missing required provider secret env vars: {}",
                        wallet.signer_type,
                        missing_env.join(", ")
                    ),
                    remedy: "Export the listed env vars before launching live commands, or configure them in the MCP server environment for agent-driven signing.".to_string(),
                });
            }
        }
    }

    // API auth — informational. Public mode still works for reads; this just
    // tells the agent whether the higher rate budget is available.
    let api_authenticated = api_auth_active(ctx);

    // One trader-state bundle feeds margin status and the position and order
    // counts. Uses ctx.wallet_override automatically via resolve_authority_name.
    let mut trader_registered = false;
    let mut collateral_usdc: Option<f64> = None;
    let mut effective_collateral_usd: Option<f64> = None;
    let mut free_margin_usd: Option<f64> = None;
    let mut available_to_withdraw_usdc: Option<f64> = None;
    let mut risk_state: Option<String> = None;
    let mut open_positions = 0;
    let mut open_orders = 0;
    match fetch_preflight_bundle(ctx).await {
        Ok(bundle) => {
            match bundle
                .views
                .iter()
                .find(|view| view.trader_subaccount_index == 0)
            {
                Some(cross) => {
                    let margin = crate::commands::margin::project_margin_status(cross);
                    trader_registered = true;
                    collateral_usdc = parse_money(&margin.collateral_balance);
                    effective_collateral_usd = parse_money(&margin.effective_collateral);
                    free_margin_usd = effective_collateral_usd
                        .zip(parse_money(&margin.initial_margin))
                        .map(|(effective, initial)| effective - initial);
                    available_to_withdraw_usdc = parse_money(&margin.available_to_withdraw);
                    risk_state = Some(margin.risk_state.clone());
                    blockers.extend(no_collateral_blocker(effective_collateral_usd));
                }
                None => blockers.push(trader_not_registered_blocker()),
            }
            // Positions / orders — informational.
            open_positions = crate::commands::position::project_positions(&bundle.views)
                .positions
                .len() as u32;
            open_orders = crate::commands::trade::project_orders(&bundle, None)
                .orders
                .len() as u32;
        }
        Err(err) => match err.code.as_str() {
            "NO_TRADER_ACCOUNT" => blockers.push(trader_not_registered_blocker()),
            _ => {
                blockers.push(Blocker {
                    code: "MARGIN_STATUS_FETCH_FAILED",
                    message: format!(
                        "Could not fetch margin status: {} ({})",
                        err.message, err.code
                    ),
                    remedy: "Run `vulcan status` to check API/RPC connectivity, then `vulcan margin status -o json` for details.".to_string(),
                });
            }
        },
    }

    let verdict = if blockers.is_empty() {
        ready_verdict(free_margin_usd)
    } else {
        format!("Not ready: {} blocker(s).", blockers.len())
    };
    let ready = blockers.is_empty();

    LiveReadiness {
        wallet,
        password_source,
        api_authenticated,
        trader_registered,
        collateral_usdc,
        effective_collateral_usd,
        free_margin_usd,
        available_to_withdraw_usdc,
        open_positions,
        open_orders,
        risk_state,
        mcp_targets,
        mcp_live_ready_target,
        blockers,
        verdict,
        ready,
    }
}

/// Scan the four well-known MCP targets and report which ones have live signing set up.
fn scan_mcp_targets() -> Vec<McpTargetState> {
    use crate::cli::agent::{AgentScope, AgentTarget};
    let targets = [
        AgentTarget::Claude,
        AgentTarget::Cursor,
        AgentTarget::Codex,
        AgentTarget::Agentskills,
    ];
    let mut out = Vec::with_capacity(targets.len());
    for target in targets {
        if let Ok(doctor) = crate::commands::agent::mcp_doctor(target, AgentScope::User, None) {
            out.push(McpTargetState {
                target: doctor.target,
                scope: doctor.scope,
                configured: doctor.configured,
                dangerous_enabled: doctor.dangerous_enabled,
                password_env_present: doctor.password_env_present,
                wallet_env_name: doctor.wallet_env_name,
            });
        }
    }
    out
}

// ── Helpers ────────────────────────────────────────────────────────────────

fn resolve_wallet_info(ctx: &AppContext) -> Option<WalletInfo> {
    if let Some(sw) = &ctx.session_wallet {
        return Some(WalletInfo {
            name: sw.wallet_name.clone(),
            address: sw.public_key.clone(),
            signer_type: "mcp_session".to_string(),
            source: WalletSource::SessionWallet,
        });
    }
    // Determine which override flag is responsible — CLI flag vs env var. Both end up
    // in `wallet_override`, so we infer source from VULCAN_WALLET_NAME presence.
    if let Some(name) = ctx.wallet_override.as_ref() {
        if ctx.wallet_store.exists(name) {
            if let Ok(wallet) = ctx.wallet_store.load(name) {
                let env_match = std::env::var("VULCAN_WALLET_NAME")
                    .ok()
                    .map(|v| v.trim().eq(name.trim()))
                    .unwrap_or(false);
                let source = if env_match {
                    WalletSource::EnvVar
                } else {
                    WalletSource::CliFlag
                };
                return Some(WalletInfo {
                    name: name.clone(),
                    signer_type: wallet.signer_kind().to_string(),
                    address: wallet.public_key,
                    source,
                });
            }
        }
    }
    let default_name = ctx.wallet_store.default_wallet().ok().flatten()?;
    let wallet = ctx.wallet_store.load(&default_name).ok()?;
    Some(WalletInfo {
        name: default_name,
        signer_type: wallet.signer_kind().to_string(),
        address: wallet.public_key,
        source: WalletSource::Default,
    })
}

fn resolve_password_source(ctx: &AppContext) -> PasswordSource {
    if ctx.session_wallet.is_some() {
        return PasswordSource::SessionWallet;
    }
    if let Ok(wallet_name) = ctx.resolved_wallet_name(None) {
        if let Ok(wallet_file) = ctx.wallet_store.load(&wallet_name) {
            if !wallet_file.is_local_encrypted() {
                return PasswordSource::RemoteSigner;
            }
        }
    }
    if std::env::var("VULCAN_WALLET_PASSWORD")
        .ok()
        .filter(|v| !v.is_empty())
        .is_some()
    {
        return PasswordSource::EnvVar;
    }
    PasswordSource::Missing
}

fn api_auth_active(ctx: &AppContext) -> bool {
    ctx.api_auth_error.is_none()
}

async fn fetch_preflight_bundle(
    ctx: &AppContext,
) -> Result<crate::commands::trader_state::TraderStateBundle, VulcanError> {
    let (_, authority) = crate::commands::trade::resolve_authority_name(ctx)?;
    crate::commands::trader_state::fetch_trader_state_bundle(ctx, &authority, 0).await
}

fn trader_not_registered_blocker() -> Blocker {
    Blocker {
        code: "TRADER_NOT_REGISTERED",
        message: "Wallet is not registered as a Phoenix trader.".to_string(),
        remedy: "Run `vulcan account register --yes` (no referral code needed; add `--referral-code <CODE>` if you have one).".to_string(),
    }
}

/// Gate on effective collateral, not USDC alone: a trader backed only by
/// native SOL (or other spot collateral) can trade with zero USDC.
fn no_collateral_blocker(effective_collateral_usd: Option<f64>) -> Option<Blocker> {
    let effective = effective_collateral_usd?;
    (effective <= 0.0).then(|| Blocker {
        code: "NO_COLLATERAL",
        message: "Trader account has no effective collateral (USDC plus discounted spot collateral such as SOL). Live orders will fail margin checks.".to_string(),
        remedy: "Deposit collateral: `vulcan margin deposit --amount <USDC>` (confirm on-chain USDC/SOL first with `vulcan wallet balance`).".to_string(),
    })
}

fn ready_verdict(free_margin_usd: Option<f64>) -> String {
    match free_margin_usd {
        Some(free) if free < 1.0 => {
            "Ready, but free margin (effective collateral minus initial margin) is below $1 — live orders will likely be size-limited.".to_string()
        }
        _ => "Ready for live strategy execution.".to_string(),
    }
}

fn parse_money(value: &str) -> Option<f64> {
    let cleaned: String = value
        .chars()
        .filter(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+'))
        .collect();
    cleaned.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sol_backed_trader_with_zero_usdc_is_not_blocked() {
        // 0 USDC, but discounted SOL collateral gives $40 of effective collateral.
        assert!(no_collateral_blocker(Some(40.0)).is_none());
    }

    #[test]
    fn zero_effective_collateral_is_blocked() {
        let blocker = no_collateral_blocker(Some(0.0)).expect("zero effective collateral blocks");
        assert_eq!(blocker.code, "NO_COLLATERAL");
        assert!(no_collateral_blocker(Some(-5.0)).is_some());
    }

    #[test]
    fn unknown_collateral_does_not_add_a_collateral_blocker() {
        assert!(no_collateral_blocker(None).is_none());
    }

    #[test]
    fn verdict_uses_free_margin_not_withdrawable_usdc() {
        // A SOL-only trader has $0 withdrawable USDC but can still have free margin.
        assert_eq!(
            ready_verdict(Some(25.0)),
            "Ready for live strategy execution."
        );
        assert!(ready_verdict(Some(0.5)).contains("free margin"));
    }
}
