//! Generic strategy ledger lifecycle helpers.

use crate::commands::trade::{ObservedSignatureStatus, TX_STATUS_UNKNOWN};
use crate::context::AppContext;
use crate::error::VulcanError;
use crate::output::OutputFormat;
use crate::strategy::log::write_tick;
use crate::strategy::types::{
    StrategyExecution, StrategyLedgerTotals, StrategyRunLedger, StrategySliceStatus, StrategyTick,
    StrategyUnknownTxOutcome,
};
use chrono::Utc;
use serde::Serialize;
use std::path::Path;

pub(crate) fn mark_step_ready(ledger: &mut StrategyRunLedger, index: u32) {
    let now = Utc::now().to_rfc3339();
    if let Some(step) = ledger.slices.iter_mut().find(|step| step.index == index) {
        step.status = StrategySliceStatus::Ready;
        step.updated_at = now.clone();
    }
    ledger.last_updated_at = now;
}

pub(crate) fn update_ledger_step(
    ledger: &mut StrategyRunLedger,
    index: u32,
    status: StrategySliceStatus,
    execution: &StrategyExecution,
) {
    let now = Utc::now().to_rfc3339();
    if let Some(step) = ledger.slices.iter_mut().find(|step| step.index == index) {
        step.status = status;
        step.tx_signature = execution.tx_signature.clone();
        step.fill_id = execution.fill_id.clone();
        step.fill_price = execution.fill_price;
        step.fill_tokens = execution.fill_tokens;
        step.fill_notional_usdc = execution.fill_notional_usdc;
        step.fee = execution.fee;
        step.note = execution.note.clone();
        if execution.action == "error" {
            step.error_code = execution
                .note
                .as_deref()
                .and_then(|note| note.split_once(':').map(|(code, _)| code.to_string()));
        }
        step.updated_at = now.clone();
        if execution.tx_signature.is_some() {
            step.submitted_at.get_or_insert_with(|| now.clone());
        }
        if matches!(status, StrategySliceStatus::Resting) {
            step.submitted_at.get_or_insert_with(|| now.clone());
        }
        if matches!(
            status,
            StrategySliceStatus::Filled | StrategySliceStatus::Partial
        ) {
            step.filled_at = Some(now.clone());
        }
        if matches!(status, StrategySliceStatus::Paused) {
            step.pause_reason = execution.note.clone();
        }
    }
    ledger.last_updated_at = now;
}

pub(crate) fn recompute_ledger_totals(ledger: &mut StrategyRunLedger) {
    let mut totals = StrategyLedgerTotals {
        planned_notional_usdc: ledger.totals.planned_notional_usdc,
        planned_tokens: ledger.totals.planned_tokens,
        planned_base_lots: ledger.totals.planned_base_lots,
        ..Default::default()
    };
    for step in &ledger.slices {
        if matches!(
            step.status,
            StrategySliceStatus::Submitted
                | StrategySliceStatus::Resting
                | StrategySliceStatus::Filled
                | StrategySliceStatus::Partial
                | StrategySliceStatus::Paused
        ) {
            totals.submitted_count += 1;
            totals.submitted_notional_usdc += step
                .executable_notional_usdc
                .or(step.planned_notional_usdc)
                .unwrap_or(0.0);
        }
        totals.executable_notional_usdc = Some(
            totals.executable_notional_usdc.unwrap_or(0.0)
                + step.executable_notional_usdc.unwrap_or(0.0),
        );
        totals.executable_tokens =
            Some(totals.executable_tokens.unwrap_or(0.0) + step.executable_tokens.unwrap_or(0.0));
        totals.executable_base_lots =
            Some(totals.executable_base_lots.unwrap_or(0) + step.executable_base_lots.unwrap_or(0));
        match step.status {
            StrategySliceStatus::Filled => totals.filled_count += 1,
            StrategySliceStatus::Partial => totals.partial_count += 1,
            StrategySliceStatus::Skipped => totals.skipped_count += 1,
            StrategySliceStatus::Paused => totals.paused_count += 1,
            StrategySliceStatus::Failed => totals.failed_count += 1,
            _ => {}
        }
        totals.filled_notional_usdc += step.fill_notional_usdc.unwrap_or(0.0);
        totals.filled_tokens += step.fill_tokens.unwrap_or(0.0);
        totals.fees += step.fee.unwrap_or(0.0);
    }
    if totals.filled_tokens.abs() > f64::EPSILON {
        totals.vwap = Some(totals.filled_notional_usdc / totals.filled_tokens);
    }
    ledger.totals = totals;
}

pub(crate) fn emit_strategy_tick<F>(
    ctx: &AppContext,
    runs_dir: &Path,
    tick: &StrategyTick,
    render_table: F,
) -> Result<(), VulcanError>
where
    F: FnOnce(&StrategyTick),
{
    write_tick(runs_dir, tick)?;
    record_strategy_event(ctx, &format!("strategy.{}.tick", tick.strategy), tick, None);
    if ctx.output_format == OutputFormat::Table {
        render_table(tick);
    } else {
        render_strategy_tick_diagnostic(tick);
    }
    Ok(())
}

pub(crate) fn record_strategy_event<T: Serialize>(
    ctx: &AppContext,
    name: &str,
    value: &T,
    error_code: Option<&str>,
) {
    let Some(log) = &ctx.agent_log else {
        return;
    };
    let result = serde_json::to_value(value).ok();
    log.record_call(
        "strategy",
        name,
        &serde_json::Value::Null,
        false,
        None,
        if error_code.is_some() { "error" } else { "ok" },
        0,
        result.as_ref(),
        error_code,
    );
}

fn render_strategy_tick_diagnostic(tick: &StrategyTick) {
    eprintln!(
        "[{}:{}] tick {} {} {} {} planned={} executable={} base_lots={}",
        tick.strategy,
        tick.run_id,
        tick.tick,
        format_tick_progress(tick),
        tick.side.as_str(),
        tick.symbol,
        format_optional_usdc(tick.planned_action.slice_notional_usdc),
        format_optional_usdc(tick.planned_action.executable_notional_usdc),
        tick.planned_action
            .executable_base_lots
            .map(|v| v.to_string())
            .unwrap_or_else(|| "n/a".to_string())
    );
    eprintln!(
        "[{}:{}] fill={} price={} tokens={} notional={} fee={}",
        tick.strategy,
        tick.run_id,
        tick.execution.action,
        tick.execution
            .fill_price
            .map(|v| format!("{:.6}", v))
            .unwrap_or_else(|| "n/a".to_string()),
        tick.execution
            .fill_tokens
            .map(|v| format!("{:.6}", v))
            .unwrap_or_else(|| "n/a".to_string()),
        tick.execution
            .fill_notional_usdc
            .map(|v| format!("{:.4} USDC", v))
            .unwrap_or_else(|| "n/a".to_string()),
        tick.execution
            .fee
            .map(|v| format!("{:.4} USDC", v))
            .unwrap_or_else(|| "n/a".to_string())
    );
    eprintln!(
        "[{}:{}] progress={:.4} USDC/{:.6} tokens remaining={} exposure={:.2}x",
        tick.strategy,
        tick.run_id,
        tick.progress.cumulative_notional_usdc,
        tick.progress.cumulative_tokens,
        tick.progress.remaining_slices,
        tick.position.exposure_ratio
    );
    if let Some(note) = tick
        .planned_action
        .rounding_note
        .as_ref()
        .or(tick.execution.note.as_ref())
    {
        eprintln!("[{}:{}] note={}", tick.strategy, tick.run_id, note);
    }
    if let Some(stop_reason) = &tick.next_tick.stop_reason {
        eprintln!("[{}:{}] stop={}", tick.strategy, tick.run_id, stop_reason);
    } else if let Some(delay) = tick.next_tick.delay_seconds {
        eprintln!("[{}:{}] next={}s", tick.strategy, tick.run_id, delay);
    }
}

fn format_optional_usdc(value: Option<f64>) -> String {
    value
        .map(|v| format!("{:.4} USDC", v))
        .unwrap_or_else(|| "n/a".to_string())
}

fn format_tick_progress(tick: &StrategyTick) -> String {
    // For grid runs, `slices_total` mirrors the ledger slice count rather than a
    // tick denominator, so "tick N/M" would suggest progress through a fixed
    // schedule that doesn't exist. Print the slice count explicitly instead.
    if tick.strategy == "grid" {
        format!("(slices: {})", tick.slices_total)
    } else if tick.slices_total > 0 && tick.slices_total < u32::MAX {
        format!("of {}", tick.slices_total)
    } else {
        String::new()
    }
}

/// First step that still needs sending. A `submitted` step with a signature
/// went on-chain (its fill may still be reconciling) and is never resent.
#[allow(dead_code)]
pub(crate) fn next_incomplete_step(ledger: &StrategyRunLedger) -> Option<u32> {
    ledger
        .slices
        .iter()
        .find(|step| {
            let sent = step.status == StrategySliceStatus::Submitted && step.tx_signature.is_some();
            !sent
                && !matches!(
                    step.status,
                    StrategySliceStatus::Filled
                        | StrategySliceStatus::Replaced
                        | StrategySliceStatus::Cancelled
                        | StrategySliceStatus::Finalized
                        | StrategySliceStatus::Skipped
                        | StrategySliceStatus::Failed
                )
        })
        .map(|step| step.index)
}

/// Pause reason for a `confirm_each` run after one slice or firing executes.
pub(crate) const CONFIRM_EACH_PAUSE_REASON: &str =
    "confirm_each: awaiting explicit resume for next slice";

/// Record `err` on the ledger when it is a `TX_STATUS_UNKNOWN` carrying a
/// signature. Returns the pause reason to use, or `None` for other errors.
pub(crate) fn record_unknown_tx_outcome(
    ledger: &mut StrategyRunLedger,
    err: &VulcanError,
    step: Option<u32>,
) -> Option<String> {
    if err.code != TX_STATUS_UNKNOWN {
        return None;
    }
    let tx_signature = err.tx_signature.clone()?;
    let reason = format!("{}: {}", err.code, err.message);
    if !ledger
        .unknown_tx_outcomes
        .iter()
        .any(|outcome| outcome.tx_signature == tx_signature)
    {
        ledger.unknown_tx_outcomes.push(StrategyUnknownTxOutcome {
            tx_signature,
            step,
            recorded_at: Utc::now().to_rfc3339(),
            note: reason.clone(),
        });
    }
    Some(reason)
}

/// What a resume learned about one unknown-outcome transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnknownTxResolution {
    Landed,
    NotLanded(String),
    StillUnknown(String),
}

/// Only an on-chain confirmation settles a transaction. A signature the RPC
/// does not return stays unknown however old it is: a lagging or
/// non-archival node can omit a landed transaction, and blockhash expiry only
/// rules out a future landing, not a past one.
pub(crate) fn classify_unknown_tx(observed: ObservedSignatureStatus) -> UnknownTxResolution {
    match observed {
        ObservedSignatureStatus::Landed => UnknownTxResolution::Landed,
        ObservedSignatureStatus::Failed(err) => {
            UnknownTxResolution::NotLanded(format!("failed on-chain: {err}"))
        }
        ObservedSignatureStatus::NotFound => UnknownTxResolution::StillUnknown(
            "not found on-chain; an absent signature does not prove the transaction never landed"
                .to_string(),
        ),
        ObservedSignatureStatus::Pending => {
            UnknownTxResolution::StillUnknown("seen but not yet confirmed".to_string())
        }
        ObservedSignatureStatus::Unavailable(err) => {
            UnknownTxResolution::StillUnknown(format!("status check failed: {err}"))
        }
    }
}

/// Look up every recorded unknown-outcome transaction on-chain once.
pub(crate) async fn resolve_unknown_tx_outcomes(
    ctx: &AppContext,
    ledger: &StrategyRunLedger,
) -> Vec<(StrategyUnknownTxOutcome, UnknownTxResolution)> {
    let rpc_client = ctx.rpc_client_async();
    let mut resolved = Vec::with_capacity(ledger.unknown_tx_outcomes.len());
    for outcome in &ledger.unknown_tx_outcomes {
        let observed = match outcome
            .tx_signature
            .parse::<solana_sdk::signature::Signature>()
        {
            Ok(sig) => {
                crate::commands::trade::observe_signature_status(&rpc_client, &sig, true).await
            }
            Err(err) => ObservedSignatureStatus::Unavailable(format!("invalid signature: {err}")),
        };
        let resolution = classify_unknown_tx(observed);
        resolved.push((outcome.clone(), resolution));
    }
    resolved
}

/// Error for a resume blocked by unreconciled transactions.
pub(crate) fn reconcile_required_error(
    run_id: &str,
    pending: &[(StrategyUnknownTxOutcome, String)],
    remedy: &str,
) -> VulcanError {
    let details = pending
        .iter()
        .map(|(outcome, why)| {
            let step = outcome
                .step
                .map(|step| format!(" (step {step})"))
                .unwrap_or_default();
            format!("{}{}: {}", outcome.tx_signature, step, why)
        })
        .collect::<Vec<_>>()
        .join("; ");
    VulcanError::validation(
        "STRATEGY_TX_RECONCILE_REQUIRED",
        format!(
            "strategy run {run_id} has submitted transactions with unknown outcomes: {details}. {remedy}"
        ),
    )
}

/// Apply a resolution to the slice that submitted the transaction.
/// `not_landed_status` is the status that makes the slice safe to handle
/// again (e.g. `Ready` for a TWAP slice whose tx failed on-chain).
pub(crate) fn apply_unknown_tx_resolution(
    ledger: &mut StrategyRunLedger,
    outcome: &StrategyUnknownTxOutcome,
    resolution: &UnknownTxResolution,
    landed_status: StrategySliceStatus,
    not_landed_status: StrategySliceStatus,
) {
    let now = Utc::now().to_rfc3339();
    ledger
        .unknown_tx_outcomes
        .retain(|recorded| recorded.tx_signature != outcome.tx_signature);
    let Some(slice) = ledger.slices.iter_mut().find(|slice| {
        slice.tx_signature.as_deref() == Some(outcome.tx_signature.as_str())
            || (outcome.step.is_some() && Some(slice.index) == outcome.step)
    }) else {
        return;
    };
    slice.updated_at = now.clone();
    slice.pause_reason = None;
    slice.error_code = None;
    match resolution {
        UnknownTxResolution::Landed => {
            // The fill size is unknown until history reconciles it; never
            // book the planned size, which overstates a partial fill.
            slice.status = landed_status;
            slice
                .tx_signature
                .get_or_insert_with(|| outcome.tx_signature.clone());
            slice.submitted_at.get_or_insert(now);
            slice.note = Some(format!(
                "tx {} confirmed on-chain at resume; fill pending history reconciliation",
                outcome.tx_signature
            ));
        }
        UnknownTxResolution::NotLanded(why) => {
            slice.status = not_landed_status;
            slice.note = Some(format!("tx {} {why}", outcome.tx_signature));
        }
        UnknownTxResolution::StillUnknown(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::types::{StrategyLedgerSlice, StrategyMode, StrategySide};

    fn slice(index: u32) -> StrategyLedgerSlice {
        StrategyLedgerSlice {
            index,
            scheduled_at: "2026-05-09T00:00:00Z".to_string(),
            planned_notional_usdc: Some(10.0),
            planned_tokens: None,
            executable_notional_usdc: Some(10.0),
            executable_tokens: Some(0.2),
            executable_base_lots: Some(200),
            status: StrategySliceStatus::Planned,
            tx_signature: None,
            fill_id: None,
            fill_price: None,
            fill_tokens: None,
            fill_notional_usdc: None,
            fee: None,
            submitted_at: None,
            filled_at: None,
            updated_at: "2026-05-09T00:00:00Z".to_string(),
            pause_reason: None,
            error_code: None,
            note: None,
            rounding_note: None,
            metadata: None,
        }
    }

    fn ledger() -> StrategyRunLedger {
        StrategyRunLedger {
            run_id: "run".to_string(),
            strategy: "twap".to_string(),
            run_label: None,
            wallet: None,
            symbol: "SOL".to_string(),
            side: StrategySide::Buy,
            mode: StrategyMode::AutoExecute,
            started_at: "2026-05-09T00:00:00Z".to_string(),
            completed_at: None,
            status: "running".to_string(),
            interval_seconds: 60,
            run_until_stopped: false,
            stale_after_seconds: None,
            slices_total: 2,
            totals: StrategyLedgerTotals::default(),
            slices: vec![slice(1), slice(2)],
            last_updated_at: "2026-05-09T00:00:00Z".to_string(),
            pause_reason: None,
            safety_policy: None,
            unknown_tx_outcomes: Vec::new(),
        }
    }

    /// Ledger whose step 1 submitted `sig` and then hit `TX_STATUS_UNKNOWN`.
    fn ledger_with_unknown_step_one() -> StrategyRunLedger {
        let mut ledger = ledger();
        let err = VulcanError::tx_failed(TX_STATUS_UNKNOWN, "transaction sig outcome unknown")
            .with_tx_signature("sig");
        let reason = record_unknown_tx_outcome(&mut ledger, &err, Some(1));
        assert!(reason.unwrap().starts_with(TX_STATUS_UNKNOWN));
        update_ledger_step(
            &mut ledger,
            1,
            StrategySliceStatus::Paused,
            &StrategyExecution {
                action: "error".to_string(),
                tx_signature: Some("sig".to_string()),
                note: Some(format!("{TX_STATUS_UNKNOWN}: unknown")),
                ..Default::default()
            },
        );
        ledger
    }

    #[test]
    fn only_status_unknown_errors_with_a_signature_are_recorded() {
        let mut ledger = ledger();
        let send_failed =
            VulcanError::tx_failed("TX_SEND_FAILED", "rejected").with_tx_signature("a");
        assert!(record_unknown_tx_outcome(&mut ledger, &send_failed, Some(1)).is_none());
        let unsigned = VulcanError::tx_failed(TX_STATUS_UNKNOWN, "no signature");
        assert!(record_unknown_tx_outcome(&mut ledger, &unsigned, Some(1)).is_none());
        assert!(ledger.unknown_tx_outcomes.is_empty());

        let ledger = ledger_with_unknown_step_one();
        assert_eq!(ledger.unknown_tx_outcomes[0].tx_signature, "sig");
        assert_eq!(ledger.unknown_tx_outcomes[0].step, Some(1));
        assert_eq!(
            ledger.slices[0].error_code.as_deref(),
            Some(TX_STATUS_UNKNOWN)
        );
    }

    #[test]
    fn only_an_onchain_error_settles_a_tx_as_not_landed() {
        // An absent signature is never "not landed", however old: a lagging
        // RPC can omit a landed tx, and auto-resending it would double-trade.
        assert!(matches!(
            classify_unknown_tx(ObservedSignatureStatus::NotFound),
            UnknownTxResolution::StillUnknown(_)
        ));
        assert!(matches!(
            classify_unknown_tx(ObservedSignatureStatus::Pending),
            UnknownTxResolution::StillUnknown(_)
        ));
        assert!(matches!(
            classify_unknown_tx(ObservedSignatureStatus::Unavailable("rpc".to_string())),
            UnknownTxResolution::StillUnknown(_)
        ));
        assert_eq!(
            classify_unknown_tx(ObservedSignatureStatus::Landed),
            UnknownTxResolution::Landed
        );
        assert!(matches!(
            classify_unknown_tx(ObservedSignatureStatus::Failed("err".to_string())),
            UnknownTxResolution::NotLanded(_)
        ));
    }

    #[test]
    fn landed_unknown_slice_is_submitted_without_a_fabricated_fill_and_not_resent() {
        let mut ledger = ledger_with_unknown_step_one();
        let outcome = ledger.unknown_tx_outcomes[0].clone();
        apply_unknown_tx_resolution(
            &mut ledger,
            &outcome,
            &UnknownTxResolution::Landed,
            StrategySliceStatus::Submitted,
            StrategySliceStatus::Ready,
        );
        recompute_ledger_totals(&mut ledger);

        assert!(ledger.unknown_tx_outcomes.is_empty());
        assert_eq!(ledger.slices[0].status, StrategySliceStatus::Submitted);
        assert_eq!(ledger.slices[0].fill_tokens, None);
        assert_eq!(ledger.slices[0].fill_notional_usdc, None);
        assert_eq!(ledger.totals.filled_tokens, 0.0);
        assert_eq!(ledger.totals.submitted_count, 1);
        assert_eq!(next_incomplete_step(&ledger), Some(2));
    }

    #[test]
    fn unlanded_unknown_slice_is_ready_to_resend() {
        let mut ledger = ledger_with_unknown_step_one();
        let outcome = ledger.unknown_tx_outcomes[0].clone();
        apply_unknown_tx_resolution(
            &mut ledger,
            &outcome,
            &UnknownTxResolution::NotLanded("failed on-chain".to_string()),
            StrategySliceStatus::Submitted,
            StrategySliceStatus::Ready,
        );

        assert!(ledger.unknown_tx_outcomes.is_empty());
        assert_eq!(ledger.slices[0].status, StrategySliceStatus::Ready);
        assert_eq!(ledger.slices[0].error_code, None);
        assert_eq!(next_incomplete_step(&ledger), Some(1));
    }

    #[test]
    fn reconcile_required_error_names_signature_and_step() {
        let ledger = ledger_with_unknown_step_one();
        let err = reconcile_required_error(
            "run",
            &[(ledger.unknown_tx_outcomes[0].clone(), "pending".to_string())],
            "remedy",
        );
        assert_eq!(err.code, "STRATEGY_TX_RECONCILE_REQUIRED");
        assert!(err.message.contains("sig (step 1): pending"));
    }
}
