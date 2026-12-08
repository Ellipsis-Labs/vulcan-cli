//! Exact order sizing and price helpers.
//!
//! Every conversion between human units (tokens, USDC, USD prices) and
//! on-chain units (base lots, quote lots, ticks) goes through
//! `phoenix_rise::math`, which converts through `Decimal` with an explicit
//! rounding mode instead of `f64` scaling. Sizing always rounds down so an
//! order never exceeds the requested token amount or USDC budget.

use crate::error::VulcanError;
use phoenix_rise::api::PhoenixMetadata;
use phoenix_rise::ix::types::Side;
use phoenix_rise::math::{
    quote_usd_to_quote_lots, BaseLots, MarketCalculator, RoundingMode, Ticks,
};

/// Basis points in 100%.
const BPS_DENOMINATOR: u32 = 10_000;

/// Market calculator for `symbol`, or `UNKNOWN_MARKET`.
pub fn market_calculator<'a>(
    metadata: &'a PhoenixMetadata,
    symbol: &str,
) -> Result<&'a MarketCalculator, VulcanError> {
    metadata.get_market_calculator(symbol).ok_or_else(|| {
        VulcanError::validation("UNKNOWN_MARKET", format!("Unknown market: {}", symbol))
    })
}

/// Whole base lots in `tokens` of the base asset, rounded down. Errors when
/// the amount is not positive or rounds to zero lots.
pub fn tokens_to_base_lots(calc: &MarketCalculator, tokens: f64) -> Result<u64, VulcanError> {
    if !tokens.is_finite() || tokens <= 0.0 {
        return Err(VulcanError::validation(
            "SIZE_TOO_SMALL",
            "tokens must be positive.",
        ));
    }
    let lots = calc
        .base_units_to_lots(tokens, RoundingMode::Floor)
        .map_err(|e| VulcanError::validation("SIZE_TOO_SMALL", format!("{tokens} tokens: {e}")))?
        .as_inner();
    if lots == 0 {
        return Err(VulcanError::validation(
            "SIZE_TOO_SMALL",
            format!(
                "Resolved size is < 1 base lot (got {} tokens, {} base-lot decimals)",
                tokens, calc.base_lot_decimals
            ),
        ));
    }
    Ok(lots)
}

/// Whole base lots that `notional_usdc` buys at `price`, rounded down so the
/// order never exceeds the budget. Errors when the budget buys no lot.
pub fn notional_to_base_lots(
    calc: &MarketCalculator,
    notional_usdc: f64,
    price: f64,
) -> Result<u64, VulcanError> {
    if !notional_usdc.is_finite() || notional_usdc <= 0.0 {
        return Err(VulcanError::validation(
            "SIZE_TOO_SMALL",
            "notional_usdc must be positive.",
        ));
    }
    if !price.is_finite() || price <= 0.0 {
        return Err(VulcanError::validation(
            "INVALID_PRICE",
            format!("price must be positive, got {price}"),
        ));
    }
    let lots = calc
        .quote_budget_to_base_lots(notional_usdc, price, RoundingMode::Floor)
        .map_err(|e| {
            VulcanError::validation("SIZE_TOO_SMALL", format!("{notional_usdc} USDC: {e}"))
        })?
        .as_inner();
    if lots == 0 {
        return Err(VulcanError::validation(
            "SIZE_TOO_SMALL",
            format!(
                "{notional_usdc} USDC buys less than 1 base lot at {price} (base-lot decimals {})",
                calc.base_lot_decimals
            ),
        ));
    }
    Ok(lots)
}

/// Base lots as tokens of the base asset.
pub fn base_lots_to_tokens(calc: &MarketCalculator, lots: u64) -> f64 {
    calc.base_lots_to_units(BaseLots::new(lots))
}

/// Base lots as an exact decimal string of tokens (e.g. `"1.25"`), correct
/// for markets with negative base-lot decimals.
pub fn base_lots_to_token_string(calc: &MarketCalculator, lots: u64) -> String {
    calc.base_lots_to_decimal(BaseLots::new(lots))
        .normalize()
        .to_string()
}

/// Signed base lots as an exact decimal string of tokens.
pub fn signed_base_lots_to_token_string(calc: &MarketCalculator, lots: i64) -> String {
    let abs = base_lots_to_token_string(calc, lots.unsigned_abs());
    if lots < 0 {
        format!("-{abs}")
    } else {
        abs
    }
}

/// USDC amount as quote lots, rounded down. Errors on a non-positive or
/// non-finite amount.
pub fn usdc_to_quote_lots(amount: f64) -> Result<u64, VulcanError> {
    if !amount.is_finite() || amount <= 0.0 {
        return Err(VulcanError::validation(
            "INVALID_COLLATERAL",
            format!("collateral must be a positive USDC amount, got {amount}"),
        ));
    }
    let lots = quote_usd_to_quote_lots(amount)
        .map_err(|e| VulcanError::validation("INVALID_COLLATERAL", format!("{amount}: {e}")))?
        .as_inner();
    if lots == 0 {
        return Err(VulcanError::validation(
            "INVALID_COLLATERAL",
            format!("collateral {amount} USDC rounds to 0 quote lots"),
        ));
    }
    Ok(lots)
}

/// Worst acceptable fill price for a market order: `reference * (1 + bps)`
/// for buys and `reference * (1 - bps)` for sells.
pub fn slippage_limit_price(
    reference_price: f64,
    side: Side,
    slippage_bps: u32,
) -> Result<f64, VulcanError> {
    if !reference_price.is_finite() || reference_price <= 0.0 {
        return Err(VulcanError::api(
            "INVALID_MARK_PRICE",
            format!("reference price must be positive, got {reference_price}"),
        ));
    }
    let factor = match side {
        Side::Bid => f64::from(BPS_DENOMINATOR) + f64::from(slippage_bps),
        Side::Ask => {
            if slippage_bps >= BPS_DENOMINATOR {
                return Err(VulcanError::validation(
                    "INVALID_SLIPPAGE",
                    format!("slippage_bps must be below {BPS_DENOMINATOR} for sells, got {slippage_bps}"),
                ));
            }
            f64::from(BPS_DENOMINATOR - slippage_bps)
        }
    };
    Ok(reference_price * factor / f64::from(BPS_DENOMINATOR))
}

/// Slippage-bounded limit price in ticks. Buys round down and sells round up,
/// so the bound never loosens past the requested slippage.
pub fn slippage_limit_ticks(
    calc: &MarketCalculator,
    reference_price: f64,
    side: Side,
    slippage_bps: u32,
) -> Result<Ticks, VulcanError> {
    let price = slippage_limit_price(reference_price, side, slippage_bps)?;
    calc.order_price_to_ticks(price, side).map_err(|e| {
        VulcanError::validation(
            "INVALID_PRICE",
            format!("slippage bound {price} does not convert to ticks: {e}"),
        )
    })
}

/// Quote lots to move from the parent so an isolated subaccount holding
/// `child_quote_lots` reaches `target_quote_lots`. Zero when already funded.
pub fn isolated_collateral_shortfall(target_quote_lots: u64, child_quote_lots: i64) -> u64 {
    let shortfall = i128::from(target_quote_lots) - i128::from(child_quote_lots);
    u64::try_from(shortfall.max(0)).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_rise::math::QuoteLotsPerBaseLotPerTick;

    /// SOL-like: 1 token = 1_000 lots, tick = 0.001 USD.
    fn sol_calc() -> MarketCalculator {
        MarketCalculator::new(3, QuoteLotsPerBaseLotPerTick::new(1))
    }

    /// Negative decimals: 1 lot = 100 tokens.
    fn bundled_calc() -> MarketCalculator {
        MarketCalculator::new(-2, QuoteLotsPerBaseLotPerTick::new(1))
    }

    #[test]
    fn tokens_round_down_never_above_request() {
        let calc = sol_calc();
        assert_eq!(tokens_to_base_lots(&calc, 1.18).unwrap(), 1_180);
        // 0.0019 tokens is 1.9 lots: must floor to 1, not round to 2.
        assert_eq!(tokens_to_base_lots(&calc, 0.0019).unwrap(), 1);
    }

    #[test]
    fn tokens_below_one_lot_rejected() {
        let err = tokens_to_base_lots(&sol_calc(), 0.0004).unwrap_err();
        assert_eq!(err.code, "SIZE_TOO_SMALL");
        let err = tokens_to_base_lots(&sol_calc(), -1.0).unwrap_err();
        assert_eq!(err.code, "SIZE_TOO_SMALL");
    }

    #[test]
    fn tokens_with_negative_decimals_bundle_units() {
        // 250 tokens at 100 tokens per lot = 2 lots, rounded down.
        assert_eq!(tokens_to_base_lots(&bundled_calc(), 250.0).unwrap(), 2);
    }

    #[test]
    fn notional_never_exceeds_budget() {
        let calc = sol_calc();
        // 100 USDC at 150 = 0.6666.. SOL = 666.6 lots -> 666, not 667.
        assert_eq!(notional_to_base_lots(&calc, 100.0, 150.0).unwrap(), 666);
        let err = notional_to_base_lots(&calc, 0.01, 150.0).unwrap_err();
        assert_eq!(err.code, "SIZE_TOO_SMALL");
        let err = notional_to_base_lots(&calc, 10.0, 0.0).unwrap_err();
        assert_eq!(err.code, "INVALID_PRICE");
    }

    #[test]
    fn lots_to_tokens_handles_negative_decimals() {
        // Regression: `10f64.powi(decimals.max(0))` reported 3 lots as 3 tokens
        // instead of 300 when decimals are negative.
        assert_eq!(base_lots_to_tokens(&bundled_calc(), 3), 300.0);
        assert_eq!(base_lots_to_token_string(&bundled_calc(), 3), "300");
        assert_eq!(base_lots_to_token_string(&sol_calc(), 1_250), "1.25");
        assert_eq!(
            signed_base_lots_to_token_string(&sol_calc(), -1_250),
            "-1.25"
        );
    }

    #[test]
    fn usdc_to_quote_lots_is_exact() {
        // `(0.29 * 1_000_000.0) as u64` is 289_999.
        assert_eq!(usdc_to_quote_lots(0.29).unwrap(), 290_000);
        assert_eq!(usdc_to_quote_lots(25.5).unwrap(), 25_500_000);
        assert_eq!(
            usdc_to_quote_lots(0.0).unwrap_err().code,
            "INVALID_COLLATERAL"
        );
    }

    #[test]
    fn buy_slippage_bound_is_above_reference() {
        let price = slippage_limit_price(100.0, Side::Bid, 50).unwrap();
        assert!((price - 100.5).abs() < 1e-9);
        // Buys round down to ticks so the bound never exceeds 100.5.
        let ticks = slippage_limit_ticks(&sol_calc(), 100.0, Side::Bid, 50).unwrap();
        assert_eq!(ticks.as_inner(), 100_500);
    }

    #[test]
    fn sell_slippage_bound_is_below_reference() {
        let price = slippage_limit_price(100.0, Side::Ask, 50).unwrap();
        assert!((price - 99.5).abs() < 1e-9);
        let ticks = slippage_limit_ticks(&sol_calc(), 100.0, Side::Ask, 50).unwrap();
        assert_eq!(ticks.as_inner(), 99_500);
    }

    #[test]
    fn slippage_bound_ticks_never_loosen() {
        // 123.4567 * 1.0001 = 123.46904567: buy floors to 123.469.
        let buy = slippage_limit_ticks(&sol_calc(), 123.4567, Side::Bid, 1).unwrap();
        assert_eq!(buy.as_inner(), 123_469);
        // 123.4567 * 0.9999 = 123.44435433: sell ceils to 123.445.
        let sell = slippage_limit_ticks(&sol_calc(), 123.4567, Side::Ask, 1).unwrap();
        assert_eq!(sell.as_inner(), 123_445);
    }

    #[test]
    fn invalid_slippage_inputs_rejected() {
        assert_eq!(
            slippage_limit_price(100.0, Side::Ask, 10_000)
                .unwrap_err()
                .code,
            "INVALID_SLIPPAGE"
        );
        assert_eq!(
            slippage_limit_price(0.0, Side::Bid, 50).unwrap_err().code,
            "INVALID_MARK_PRICE"
        );
    }

    #[test]
    fn collateral_shortfall_tops_up_to_target() {
        assert_eq!(
            isolated_collateral_shortfall(10_000_000, 4_000_000),
            6_000_000
        );
        assert_eq!(isolated_collateral_shortfall(10_000_000, 12_000_000), 0);
        // USDC debt in the child is repaid before counting toward the target.
        assert_eq!(
            isolated_collateral_shortfall(10_000_000, -1_000_000),
            11_000_000
        );
    }
}
