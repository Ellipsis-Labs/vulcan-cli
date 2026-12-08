//! Shared execution helpers for strategy runners.

use crate::cli::paper::{PaperOrderArgs, PaperOrderTypeArg};
use crate::commands::margin::MarginStatusResult;
use crate::commands::position::PositionListResult;
use crate::commands::{margin, market, paper, position, trade};
use crate::context::AppContext;
use crate::error::VulcanError;
use crate::paper::PaperSide;
use crate::strategy::types::{
    StrategyAccountHealth, StrategyExecution, StrategyMarginMode, StrategyMarketSnapshot,
    StrategyPositionSnapshot, StrategySide,
};
use phoenix_rise::ix::types::Side;

pub(crate) async fn execute_paper_market(
    ctx: &AppContext,
    symbol: &str,
    side: StrategySide,
    tokens: Option<f64>,
    notional_usdc: Option<f64>,
) -> Result<StrategyExecution, VulcanError> {
    let args = PaperOrderArgs {
        symbol: symbol.to_string(),
        order_type: PaperOrderTypeArg::Market,
        size: None,
        tokens,
        notional_usdc,
        price: None,
        tp: None,
        sl: None,
    };
    let side = match side {
        StrategySide::Buy => PaperSide::Buy,
        StrategySide::Sell => PaperSide::Sell,
    };
    let result = paper::order(ctx, side, args).await?;
    let fill = result.fill.as_ref();
    Ok(StrategyExecution {
        action: result.action,
        fill_id: fill.map(|fill| fill.fill_id.clone()),
        tx_signature: None,
        fill_price: fill.map(|fill| fill.price),
        fill_tokens: fill.map(|fill| fill.size_tokens),
        fill_notional_usdc: fill.map(|fill| fill.price * fill.size_tokens),
        fee: fill.map(|fill| fill.fee),
        note: None,
    })
}

pub(crate) fn dry_run_market(
    side: StrategySide,
    tokens: Option<f64>,
    notional_usdc: Option<f64>,
    market: &StrategyMarketSnapshot,
) -> StrategyExecution {
    let fill_tokens = tokens.or_else(|| notional_usdc.map(|notional| notional / market.mark_price));
    let fill_notional =
        notional_usdc.or_else(|| fill_tokens.map(|tokens| tokens * market.mark_price));
    StrategyExecution {
        action: format!("dry_run_{}_market", side.as_str()),
        fill_id: None,
        tx_signature: None,
        fill_price: Some(market.mark_price),
        fill_tokens,
        fill_notional_usdc: fill_notional,
        fee: Some(0.0),
        note: Some("dry run: no paper or live order submitted".to_string()),
    }
}

pub(crate) struct LiveMarketRequest<'a> {
    pub(crate) symbol: &'a str,
    pub(crate) side: StrategySide,
    pub(crate) tokens: Option<f64>,
    pub(crate) notional_usdc: Option<f64>,
    pub(crate) market: &'a StrategyMarketSnapshot,
    pub(crate) margin_mode: StrategyMarginMode,
    pub(crate) isolated_collateral: Option<f64>,
}

#[allow(dead_code)]
pub(crate) async fn execute_live_market(
    ctx: &AppContext,
    request: LiveMarketRequest<'_>,
) -> Result<StrategyExecution, VulcanError> {
    let spec = if let Some(tokens) = request.tokens {
        trade::SizeSpec::Tokens(tokens)
    } else if let Some(notional) = request.notional_usdc {
        trade::SizeSpec::Notional(notional)
    } else {
        return Err(VulcanError::validation(
            "MISSING_STRATEGY_SIZE",
            "provide either notional_usdc or tokens",
        ));
    };
    let resolved = trade::resolve_base_lots(ctx, request.symbol, spec).await?;
    let side_sdk = match request.side {
        StrategySide::Buy => Side::Bid,
        StrategySide::Sell => Side::Ask,
    };
    let mut order = trade::execute_market_order_inner(
        ctx,
        request.symbol,
        resolved.base_lots,
        side_sdk,
        None,
        None,
        request.margin_mode == StrategyMarginMode::Isolated,
        request.isolated_collateral,
        None,
        false,
        None,
    )
    .await?;
    order.quoted_mark = resolved.quoted_mark;

    let fill_tokens = base_lots_to_tokens(ctx, request.symbol, order.size as u64)
        .await
        .ok();
    let fill_price = order.quoted_mark.or(Some(request.market.mark_price));
    let mut execution = StrategyExecution {
        action: order.action,
        fill_id: None,
        tx_signature: order.tx_signature.clone(),
        fill_price,
        fill_tokens,
        fill_notional_usdc: fill_tokens
            .zip(fill_price)
            .map(|(tokens, price)| tokens * price),
        fee: None,
        note: None,
    };

    if order.dry_run {
        execution.action = format!("dry_run_live_{}_market", request.side.as_str());
        execution.fee = Some(0.0);
        execution.note = Some("dry run: no live order submitted".to_string());
    }
    Ok(execution)
}

pub(crate) async fn execute_live_market_base_lots(
    ctx: &AppContext,
    symbol: &str,
    side: StrategySide,
    base_lots: u64,
    market: &StrategyMarketSnapshot,
    margin_mode: StrategyMarginMode,
    isolated_collateral: Option<f64>,
) -> Result<StrategyExecution, VulcanError> {
    let side_sdk = match side {
        StrategySide::Buy => Side::Bid,
        StrategySide::Sell => Side::Ask,
    };
    let order = trade::execute_market_order_inner(
        ctx,
        symbol,
        base_lots as f64,
        side_sdk,
        None,
        None,
        margin_mode == StrategyMarginMode::Isolated,
        isolated_collateral,
        None,
        false,
        None,
    )
    .await?;
    let fill_tokens = base_lots_to_tokens(ctx, symbol, order.size as u64)
        .await
        .ok();
    let fill_price = Some(market.mark_price);
    let mut execution = StrategyExecution {
        action: order.action,
        fill_id: None,
        tx_signature: order.tx_signature.clone(),
        fill_price,
        fill_tokens,
        fill_notional_usdc: fill_tokens
            .zip(fill_price)
            .map(|(tokens, price)| tokens * price),
        fee: None,
        note: None,
    };
    if order.dry_run {
        execution.action = format!("dry_run_live_{}_market", side.as_str());
        execution.fee = Some(0.0);
        execution.note = Some("dry run: no live order submitted".to_string());
    }
    Ok(execution)
}

pub(crate) async fn base_lots_to_tokens(
    ctx: &AppContext,
    symbol: &str,
    base_lots: u64,
) -> Result<f64, VulcanError> {
    let metadata = ctx.metadata().await?;
    let calc = crate::commands::sizing::market_calculator(metadata, symbol)?;
    Ok(crate::commands::sizing::base_lots_to_tokens(
        calc, base_lots,
    ))
}

/// Market snapshot for a strategy tick from one market-view request.
pub(crate) async fn market_snapshot(
    ctx: &AppContext,
    symbol: &str,
) -> Result<StrategyMarketSnapshot, VulcanError> {
    let stats = market::fetch_market_stats(ctx, symbol).await?;
    let (mark_price, mid_price) = market::mark_and_mid_price(&stats, symbol)?;
    Ok(StrategyMarketSnapshot {
        mark_price,
        mid_price,
        funding_rate: stats.market.current_funding_rate_percentage / 100.0,
    })
}

/// Live position and account health for `symbol` from one trader-state
/// bundle fetch.
pub(crate) async fn live_account_snapshot(
    ctx: &AppContext,
    symbol: &str,
    fallback_mark: f64,
) -> Result<(StrategyPositionSnapshot, StrategyAccountHealth), VulcanError> {
    let (bundle, _) = position::get_all_trader_state_bundle(ctx).await?;
    let cross = bundle
        .views
        .iter()
        .find(|view| view.trader_subaccount_index == 0)
        .ok_or_else(|| {
            VulcanError::api(
                "NO_TRADER_ACCOUNT",
                "No registered trader account found. Use 'vulcan account register' first.",
            )
        })?;
    let margin = margin::project_margin_status(cross);
    let positions = position::project_positions(&bundle.views);
    Ok(project_live_account_snapshot(
        &margin,
        &positions,
        symbol,
        fallback_mark,
    ))
}

fn project_live_account_snapshot(
    margin: &MarginStatusResult,
    positions: &PositionListResult,
    symbol: &str,
    fallback_mark: f64,
) -> (StrategyPositionSnapshot, StrategyAccountHealth) {
    let equity = parse_f64(&margin.effective_collateral);
    let symbol_upper = symbol.to_ascii_uppercase();
    let position = positions
        .positions
        .iter()
        .find(|position| {
            position
                .symbol
                .split_whitespace()
                .next()
                .unwrap_or(position.symbol.as_str())
                .eq_ignore_ascii_case(&symbol_upper)
        })
        .map(|position| {
            let size_tokens = parse_f64(&position.size).unwrap_or(0.0).abs();
            let mark_resolved = parse_f64(&position.mark_price).unwrap_or(fallback_mark);
            let notional_usdc = size_tokens * mark_resolved;
            let exposure_ratio = equity
                .filter(|equity| equity.abs() >= f64::EPSILON)
                .map(|equity| notional_usdc / equity)
                .unwrap_or_default();
            let entry_price = parse_f64(&position.entry_price);
            let liquidation_price = parse_f64(&position.liquidation_price);
            let distance_to_liq_bps = liquidation_price.and_then(|liq| {
                if mark_resolved.abs() < f64::EPSILON || liq.abs() < f64::EPSILON {
                    return None;
                }
                let is_long = position.side.eq_ignore_ascii_case("long")
                    || position.side.eq_ignore_ascii_case("buy");
                // Long: safer when mark > liq. Short: safer when mark < liq.
                let signed = if is_long {
                    (mark_resolved - liq) / mark_resolved
                } else {
                    (liq - mark_resolved) / mark_resolved
                };
                Some(signed * 10_000.0)
            });
            let unrealized_pnl_pct = parse_f64(
                &position
                    .unrealized_pnl_pct
                    .trim_end_matches('%')
                    .replace(',', ""),
            );
            StrategyPositionSnapshot {
                side: Some(position.side.clone()),
                size_tokens,
                size_lots: None,
                mark_price: Some(mark_resolved),
                notional_usdc,
                unrealized_pnl: parse_f64(&position.unrealized_pnl).unwrap_or(0.0),
                exposure_ratio,
                entry_price,
                liquidation_price,
                distance_to_liq_bps,
                unrealized_pnl_pct,
                initial_margin_usdc: parse_f64(&position.initial_margin),
                maintenance_margin_usdc: parse_f64(&position.maintenance_margin),
                leverage: Some(exposure_ratio),
            }
        })
        .unwrap_or_default();
    let health = StrategyAccountHealth {
        equity,
        collateral: Some(margin.collateral_balance.clone()),
        available_balance: Some(margin.available_to_withdraw.clone()),
        risk_state: Some(margin.risk_state.clone()),
    };
    (position, health)
}

pub(crate) fn parse_f64(value: &str) -> Option<f64> {
    let cleaned: String = value
        .chars()
        .filter(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+'))
        .collect();
    cleaned.parse::<f64>().ok()
}
