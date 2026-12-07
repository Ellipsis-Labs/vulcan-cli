//! Trader-state snapshot support.
//!
//! Fetches `GET /v1/trader/state/{authority}` through the Rise SDK. The SDK
//! [`Trader`] built from that snapshot drives margin math, so spot collateral
//! (native SOL and other collateral assets) is valued together with quote
//! collateral. The owned row views below are what Vulcan's order, trigger and
//! sweep paths read.

use crate::commands::conditional_orders::{
    project_all_trader_state_order_data, project_trader_state_order_data_for_subaccount,
    ConditionalTriggerView, TraderStateLimitOrderView, TraderStateOrderData,
};
use crate::context::AppContext;
use crate::error::VulcanError;
use phoenix_rise::api::{
    decimal_from_quote_lots, decimal_from_signed_base_lots, decimal_from_signed_quote_lots,
    PhoenixMetadata, SubaccountState, Trader, TraderKey,
};
use phoenix_rise::math::{
    static_liquidation_price_ticks, BaseLots, LimitOrder as MarginLimitOrder, MarketMargin,
    QuoteLots, Side as MarginSide, SignedBaseLots, SignedQuoteLots, StaticLiquidationPriceParams,
    Ticks, TraderPortfolio, TraderPortfolioMargin,
};
use phoenix_rise::types::prelude::{
    CollateralAssetsResponse, CooldownStatus, Decimal as UiDecimal, MarketStatsUpdate,
    Side as ApiSide, TraderStateCapabilities,
    TraderStateConditionalTrigger as SdkConditionalTrigger,
    TraderStateMarketLimitOrderEvent as SdkLimitOrderEvent, TraderStatePayload,
    TraderStatePositionSnapshot as SdkPositionSnapshot, TraderStateServerMessage,
    TraderStateSnapshot as SdkTraderStateSnapshot,
    TraderStateSnapshotResponse as SdkTraderStateResponse,
    TraderStateSubaccountSnapshot as SdkSubaccountSnapshot, TraderStateTrigger as SdkTrigger,
    TraderStateTriggerRow as SdkTriggerRow,
};
use serde::Serialize;
use solana_pubkey::Pubkey;
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone)]
pub(crate) struct TraderStateResponse {
    pub(crate) trader_pda_index: u8,
    pub(crate) snapshot: TraderStateSnapshot,
    /// SDK trader state built from the same snapshot, including raw spot
    /// collateral balances and locked deposits.
    pub(crate) trader: Trader,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateSnapshot {
    pub(crate) capabilities: Option<TraderStateCapabilities>,
    pub(crate) maker_fee_override_multiplier: f64,
    pub(crate) taker_fee_override_multiplier: f64,
    pub(crate) subaccounts: Vec<TraderStateSubaccount>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateSubaccount {
    pub(crate) subaccount_index: u8,
    pub(crate) capabilities: Option<TraderStateCapabilities>,
    pub(crate) cooldown_status: Option<CooldownStatus>,
    pub(crate) positions: Vec<TraderStatePosition>,
    pub(crate) orders: Vec<TraderStateMarketOrders>,
    pub(crate) triggers: Vec<TraderStatePositionTriggers>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStatePosition {
    pub(crate) symbol: String,
    pub(crate) base_position_lots: String,
    pub(crate) entry_price_usd: String,
    pub(crate) virtual_quote_position_lots: String,
    pub(crate) unsettled_funding_quote_lots: String,
    pub(crate) accumulated_funding_quote_lots: String,
    pub(crate) take_profit_triggers: Vec<TraderStateTriggerRow>,
    pub(crate) stop_loss_triggers: Vec<TraderStateTriggerRow>,
    pub(crate) conditional_take_profit_triggers: Vec<TraderStateTriggerRow>,
    pub(crate) conditional_stop_loss_triggers: Vec<TraderStateTriggerRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStatePositionTriggers {
    pub(crate) symbol: String,
    pub(crate) take_profit_triggers: Vec<TraderStateTriggerRow>,
    pub(crate) stop_loss_triggers: Vec<TraderStateTriggerRow>,
    pub(crate) conditional_take_profit_triggers: Vec<TraderStateTriggerRow>,
    pub(crate) conditional_stop_loss_triggers: Vec<TraderStateTriggerRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateMarketOrders {
    pub(crate) symbol: String,
    pub(crate) orders: Vec<TraderStateLimitOrderRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateLimitOrderRow {
    pub(crate) order_sequence_number: String,
    pub(crate) side: ApiSide,
    pub(crate) price_ticks: String,
    pub(crate) price_usd: Option<String>,
    pub(crate) size_remaining_lots: String,
    pub(crate) initial_size_lots: String,
    pub(crate) reduce_only: bool,
    pub(crate) is_stop_loss: bool,
    pub(crate) status: String,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateTriggerRow {
    pub(crate) take_profit_id: Option<String>,
    pub(crate) stop_loss_id: Option<String>,
    pub(crate) conditional_take_profit_id: Option<String>,
    pub(crate) conditional_stop_loss_id: Option<String>,
    pub(crate) trigger: TraderStateTrigger,
    pub(crate) status: String,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateTrigger {
    pub(crate) trigger_price_ticks: String,
    pub(crate) side: ApiSide,
    pub(crate) max_size_lots: Option<String>,
    pub(crate) fillable_size_lots: Option<String>,
    pub(crate) filled_size_lots: Option<String>,
    pub(crate) use_percent: Option<bool>,
    pub(crate) percent: Option<u64>,
}

impl TraderStateResponse {
    pub(crate) fn from_sdk(authority: Pubkey, response: SdkTraderStateResponse) -> Self {
        let mut trader = Trader::new(TraderKey::new_with_idx(
            authority,
            response.trader_pda_index,
            0,
        ));
        let snapshot = TraderStateSnapshot::from_sdk(&response.snapshot);
        trader.apply_update(&TraderStateServerMessage {
            authority: response.authority,
            trader_pda_index: response.trader_pda_index,
            slot: response.slot,
            content: TraderStatePayload::Snapshot(response.snapshot),
        });
        Self {
            trader_pda_index: response.trader_pda_index,
            snapshot,
            trader,
        }
    }

    pub(crate) fn find_position(
        &self,
        symbol: &str,
    ) -> Option<(&TraderStateSubaccount, &TraderStatePosition)> {
        self.snapshot.find_position(symbol)
    }

    pub(crate) fn find_position_in_subaccount(
        &self,
        subaccount_index: u8,
        symbol: &str,
    ) -> Option<(&TraderStateSubaccount, &TraderStatePosition)> {
        self.snapshot
            .find_position_in_subaccount(subaccount_index, symbol)
    }

    pub(crate) fn find_subaccount(&self, subaccount_index: u8) -> Option<&TraderStateSubaccount> {
        self.snapshot.find_subaccount(subaccount_index)
    }

    pub(crate) fn has_cross_margin_subaccount(&self) -> bool {
        self.find_subaccount(0).is_some()
    }

    pub(crate) fn to_sdk_trader_for_isolated_builder(&self) -> Trader {
        self.trader.clone()
    }

    /// Asset indexes of spot collateral with a positive balance in any
    /// subaccount.
    fn held_spot_asset_indexes(&self) -> BTreeSet<u32> {
        self.trader
            .subaccounts
            .values()
            .flat_map(|subaccount| subaccount.spot_collaterals.values())
            .filter(|spot| spot.balance > 0)
            .map(|spot| spot.asset_index)
            .collect()
    }
}

impl TraderStateSnapshot {
    fn from_sdk(snapshot: &SdkTraderStateSnapshot) -> Self {
        Self {
            capabilities: Some(snapshot.capabilities.clone()),
            maker_fee_override_multiplier: snapshot.maker_fee_override_multiplier,
            taker_fee_override_multiplier: snapshot.taker_fee_override_multiplier,
            subaccounts: snapshot
                .subaccounts
                .iter()
                .map(TraderStateSubaccount::from_sdk)
                .collect(),
        }
    }

    pub(crate) fn find_position(
        &self,
        symbol: &str,
    ) -> Option<(&TraderStateSubaccount, &TraderStatePosition)> {
        let symbol_upper = symbol.to_ascii_uppercase();
        self.subaccounts.iter().find_map(|subaccount| {
            subaccount
                .positions
                .iter()
                .find(|position| position.symbol.to_ascii_uppercase() == symbol_upper)
                .map(|position| (subaccount, position))
        })
    }

    pub(crate) fn find_position_in_subaccount(
        &self,
        subaccount_index: u8,
        symbol: &str,
    ) -> Option<(&TraderStateSubaccount, &TraderStatePosition)> {
        let symbol_upper = symbol.to_ascii_uppercase();
        self.find_subaccount(subaccount_index)
            .and_then(|subaccount| {
                subaccount
                    .positions
                    .iter()
                    .find(|position| position.symbol.to_ascii_uppercase() == symbol_upper)
                    .map(|position| (subaccount, position))
            })
    }

    pub(crate) fn find_subaccount(&self, subaccount_index: u8) -> Option<&TraderStateSubaccount> {
        self.subaccounts
            .iter()
            .find(|subaccount| subaccount.subaccount_index == subaccount_index)
    }

    fn referenced_symbols(&self) -> BTreeSet<String> {
        let mut symbols = BTreeSet::new();
        for subaccount in &self.subaccounts {
            for position in &subaccount.positions {
                symbols.insert(position.symbol.to_ascii_uppercase());
            }
            for orders in &subaccount.orders {
                symbols.insert(orders.symbol.to_ascii_uppercase());
            }
            for triggers in &subaccount.triggers {
                symbols.insert(triggers.symbol.to_ascii_uppercase());
            }
        }
        symbols
    }
}

impl TraderStateSubaccount {
    fn from_sdk(subaccount: &SdkSubaccountSnapshot) -> Self {
        Self {
            subaccount_index: subaccount.subaccount_index,
            capabilities: subaccount.capabilities.clone(),
            cooldown_status: subaccount.cooldown_status.clone(),
            positions: subaccount
                .positions
                .iter()
                .map(TraderStatePosition::from_sdk)
                .collect(),
            orders: subaccount
                .orders
                .iter()
                .map(|market| TraderStateMarketOrders {
                    symbol: market.symbol.clone(),
                    orders: market
                        .orders
                        .iter()
                        .map(TraderStateLimitOrderRow::from_sdk)
                        .collect(),
                })
                .collect(),
            triggers: subaccount
                .triggers
                .iter()
                .map(|entry| TraderStatePositionTriggers::from_sdk(&entry.symbol, &entry.triggers))
                .collect(),
        }
    }

    pub(crate) fn has_positions_except(&self, symbol: &str) -> bool {
        let symbol_upper = symbol.to_ascii_uppercase();
        self.positions.iter().any(|position| {
            position.symbol.to_ascii_uppercase() != symbol_upper && position.base_lots() != 0
        })
    }

    pub(crate) fn has_open_order_like_rows(&self) -> bool {
        count_open_limit_orders(self) > 0 || count_open_conditional_orders(self) > 0
    }

    pub(crate) fn sweep_blocker(&self, closing_symbol: Option<&str>) -> Option<String> {
        if let Some(symbol) = closing_symbol {
            if self.has_positions_except(symbol) {
                return Some("subaccount has another open position".to_string());
            }
        } else if self
            .positions
            .iter()
            .any(|position| position.base_lots() != 0)
        {
            return Some("subaccount has an open position".to_string());
        }

        if self.has_open_order_like_rows() {
            return Some("subaccount has open limit or conditional orders".to_string());
        }

        None
    }
}

impl TraderStatePosition {
    fn from_sdk(snapshot: &SdkPositionSnapshot) -> Self {
        let row = &snapshot.position;
        Self {
            symbol: snapshot.symbol.clone(),
            base_position_lots: row.base_position_lots.clone(),
            entry_price_usd: row.entry_price_usd.clone(),
            virtual_quote_position_lots: row.virtual_quote_position_lots.clone(),
            unsettled_funding_quote_lots: row.unsettled_funding_quote_lots.clone(),
            accumulated_funding_quote_lots: row.accumulated_funding_quote_lots.clone(),
            take_profit_triggers: row
                .take_profit_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    take_profit_id: Some(t.take_profit_id.clone()),
                    ..TraderStateTriggerRow::plain(&t.trigger, &t.status)
                })
                .collect(),
            stop_loss_triggers: row
                .stop_loss_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    stop_loss_id: Some(t.stop_loss_id.clone()),
                    ..TraderStateTriggerRow::plain(&t.trigger, &t.status)
                })
                .collect(),
            conditional_take_profit_triggers: row
                .conditional_take_profit_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    conditional_take_profit_id: Some(t.conditional_take_profit_id.clone()),
                    ..TraderStateTriggerRow::conditional(&t.trigger, &t.status)
                })
                .collect(),
            conditional_stop_loss_triggers: row
                .conditional_stop_loss_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    conditional_stop_loss_id: Some(t.conditional_stop_loss_id.clone()),
                    ..TraderStateTriggerRow::conditional(&t.trigger, &t.status)
                })
                .collect(),
        }
    }

    pub(crate) fn base_lots(&self) -> i64 {
        parse_i64(&self.base_position_lots)
    }

    pub(crate) fn abs_base_lots(&self) -> u64 {
        self.base_lots().unsigned_abs()
    }

    pub(crate) fn is_long(&self) -> bool {
        self.base_lots() >= 0
    }
}

impl TraderStatePositionTriggers {
    fn from_sdk(symbol: &str, row: &SdkTriggerRow) -> Self {
        Self {
            symbol: symbol.to_string(),
            take_profit_triggers: row
                .take_profit_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    take_profit_id: Some(t.take_profit_id.clone()),
                    ..TraderStateTriggerRow::plain(&t.trigger, &t.status)
                })
                .collect(),
            stop_loss_triggers: row
                .stop_loss_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    stop_loss_id: Some(t.stop_loss_id.clone()),
                    ..TraderStateTriggerRow::plain(&t.trigger, &t.status)
                })
                .collect(),
            conditional_take_profit_triggers: row
                .conditional_take_profit_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    conditional_take_profit_id: Some(t.conditional_take_profit_id.clone()),
                    ..TraderStateTriggerRow::conditional(&t.trigger, &t.status)
                })
                .collect(),
            conditional_stop_loss_triggers: row
                .conditional_stop_loss_triggers
                .iter()
                .map(|t| TraderStateTriggerRow {
                    conditional_stop_loss_id: Some(t.conditional_stop_loss_id.clone()),
                    ..TraderStateTriggerRow::conditional(&t.trigger, &t.status)
                })
                .collect(),
        }
    }
}

impl TraderStateLimitOrderRow {
    fn from_sdk(order: &SdkLimitOrderEvent) -> Self {
        Self {
            order_sequence_number: order.order_sequence_number.clone(),
            side: order.side,
            price_ticks: order.price_ticks.clone(),
            price_usd: Some(order.price_usd.clone()),
            size_remaining_lots: order.size_remaining_lots.clone(),
            initial_size_lots: order.initial_size_lots.clone(),
            reduce_only: order.reduce_only,
            is_stop_loss: order.is_stop_loss,
            status: order.status.clone(),
        }
    }
}

impl TraderStateTriggerRow {
    fn plain(trigger: &SdkTrigger, status: &str) -> Self {
        Self {
            take_profit_id: None,
            stop_loss_id: None,
            conditional_take_profit_id: None,
            conditional_stop_loss_id: None,
            trigger: TraderStateTrigger {
                trigger_price_ticks: trigger.trigger_price_ticks.clone(),
                side: trigger.side,
                max_size_lots: None,
                fillable_size_lots: None,
                filled_size_lots: None,
                use_percent: None,
                percent: None,
            },
            status: status.to_string(),
        }
    }

    fn conditional(trigger: &SdkConditionalTrigger, status: &str) -> Self {
        let mut row = Self::plain(&trigger.trigger, status);
        row.trigger.max_size_lots = Some(trigger.max_size_lots.clone());
        row.trigger.fillable_size_lots = Some(trigger.fillable_size_lots.clone());
        row.trigger.filled_size_lots = Some(trigger.filled_size_lots.clone());
        row.trigger.use_percent = Some(trigger.use_percent);
        row.trigger.percent = Some(u64::from(trigger.percent));
        row
    }
}

fn parse_i64(value: &str) -> i64 {
    value.parse().unwrap_or_default()
}

fn parse_open_u64(value: &str) -> Option<u64> {
    value.parse().ok()
}

fn status_is_open(status: &str) -> bool {
    let status = status.trim();
    status.is_empty()
        || status.eq_ignore_ascii_case("active")
        || status.eq_ignore_ascii_case("open")
}

/// One spot collateral asset held by a subaccount, valued for margin.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpotCollateralBalance {
    pub symbol: String,
    pub asset_index: u32,
    /// Balance in token units (for example SOL, not lamports).
    pub balance: String,
    /// Undiscounted USD value. Zero when the asset has no price.
    pub value_usd: String,
    /// USD value counted toward margin after the collateral discount.
    pub collateral_value_usd: String,
    /// Share of the value counted toward margin, in basis points.
    pub retained_bps: u64,
    /// False when no price or collateral config is available, so the asset
    /// counts as zero toward margin.
    pub priced: bool,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct ComputedTraderView {
    pub(crate) flags: u16,
    pub(crate) state: String,
    pub(crate) trader_key: String,
    pub(crate) trader_pda_index: u8,
    pub(crate) trader_subaccount_index: u8,
    pub(crate) authority: String,
    /// Quote (USDC) collateral only.
    pub(crate) collateral_balance: UiDecimal,
    /// Quote collateral + discounted uPnL + unsettled funding + discounted
    /// spot collateral.
    pub(crate) effective_collateral: UiDecimal,
    pub(crate) effective_collateral_for_withdrawals: UiDecimal,
    /// Most USDC withdrawable now. Spot collateral backs the margin check but
    /// is never paid out as USDC.
    pub(crate) withdrawable_quote_collateral: UiDecimal,
    /// Discounted value of all spot collateral counted toward margin.
    pub(crate) spot_collateral_value: UiDecimal,
    pub(crate) spot_collaterals: Vec<SpotCollateralBalance>,
    pub(crate) unrealized_pnl: UiDecimal,
    pub(crate) discounted_unrealized_pnl: UiDecimal,
    pub(crate) unsettled_funding_owed: UiDecimal,
    pub(crate) accumulated_funding: UiDecimal,
    pub(crate) portfolio_value: UiDecimal,
    pub(crate) maintenance_margin: UiDecimal,
    pub(crate) cancel_margin: UiDecimal,
    pub(crate) initial_margin: UiDecimal,
    pub(crate) initial_margin_for_withdrawals: UiDecimal,
    pub(crate) risk_state: String,
    pub(crate) risk_tier: String,
    pub(crate) positions: Vec<ComputedPositionView>,
    pub(crate) limit_orders: Vec<TraderStateLimitOrderView>,
    pub(crate) conditional_triggers: Vec<ConditionalTriggerView>,
    pub(crate) num_open_limit_orders: usize,
    pub(crate) num_open_conditional_orders: usize,
    pub(crate) maker_fee_override_multiplier: f64,
    pub(crate) taker_fee_override_multiplier: f64,
    pub(crate) max_positions: u64,
    pub(crate) last_deposit_slot: u64,
    pub(crate) is_in_active_traders: bool,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct ComputedPositionView {
    pub(crate) symbol: String,
    pub(crate) position_size: UiDecimal,
    pub(crate) virtual_quote_position: UiDecimal,
    pub(crate) entry_price: UiDecimal,
    pub(crate) unrealized_pnl: UiDecimal,
    pub(crate) discounted_unrealized_pnl: UiDecimal,
    pub(crate) position_value: UiDecimal,
    pub(crate) initial_margin: UiDecimal,
    pub(crate) maintenance_margin: UiDecimal,
    /// `-1` when no liquidation price exists or it cannot be computed
    /// (including when spot collateral has no price).
    pub(crate) liquidation_price: UiDecimal,
    pub(crate) take_profit_price: Option<UiDecimal>,
    pub(crate) stop_loss_price: Option<UiDecimal>,
    pub(crate) unsettled_funding: UiDecimal,
    pub(crate) accumulated_funding: UiDecimal,
}

#[derive(Debug, Clone)]
pub(crate) struct TraderStateBundle {
    pub(crate) state: TraderStateResponse,
    pub(crate) views: Vec<ComputedTraderView>,
    pub(crate) order_data: TraderStateOrderData,
}

pub(crate) async fn fetch_computed_trader_views(
    ctx: &AppContext,
    authority: &Pubkey,
) -> Result<Vec<ComputedTraderView>, VulcanError> {
    Ok(fetch_trader_state_bundle(ctx, authority, 0).await?.views)
}

pub(crate) async fn fetch_trader_state_bundle(
    ctx: &AppContext,
    authority: &Pubkey,
    pda_index: u8,
) -> Result<TraderStateBundle, VulcanError> {
    let state = fetch_trader_state_snapshot(ctx, authority, pda_index).await?;
    compute_trader_state_bundle(ctx, *authority, state).await
}

async fn compute_trader_state_bundle(
    ctx: &AppContext,
    authority: Pubkey,
    state: TraderStateResponse,
) -> Result<TraderStateBundle, VulcanError> {
    let mut metadata = ctx.metadata().await?.clone();
    hydrate_metadata_for_trader_state(ctx, &mut metadata, &state).await?;
    let views = compute_trader_views_from_state(&authority, &state, &metadata)?;
    let order_data = project_all_trader_state_order_data(&state.snapshot, &metadata);
    Ok(TraderStateBundle {
        state,
        views,
        order_data,
    })
}

pub(crate) async fn fetch_trader_state_snapshot(
    ctx: &AppContext,
    authority: &Pubkey,
    pda_index: u8,
) -> Result<TraderStateResponse, VulcanError> {
    let response = ctx
        .http_client
        .traders()
        .get_trader_state_snapshot(authority, Some(pda_index))
        .await
        .map_err(|e| VulcanError::api("TRADER_STATE_FETCH_FAILED", e.to_string()))?;
    Ok(TraderStateResponse::from_sdk(*authority, response))
}

pub(crate) async fn try_fetch_trader_state_snapshot(
    ctx: &AppContext,
    authority: &Pubkey,
    pda_index: u8,
) -> Result<Option<TraderStateResponse>, VulcanError> {
    match ctx
        .http_client
        .traders()
        .get_trader_state_snapshot(authority, Some(pda_index))
        .await
    {
        Ok(response) => Ok(Some(TraderStateResponse::from_sdk(*authority, response))),
        Err(err) if err.status() == Some(404) => Ok(None),
        Err(err) => Err(VulcanError::api(
            "TRADER_STATE_FETCH_FAILED",
            err.to_string(),
        )),
    }
}

/// How the trader's held (positive-balance) spot collateral is priced,
/// according to `metadata`'s collateral registry. Unheld registry entries are
/// ignored, so an unavailable price for collateral the trader does not hold
/// never blocks margin.
#[derive(Debug, Default, PartialEq, Eq)]
struct HeldSpotPricing {
    /// Perp markets whose index price values held collateral (uppercased).
    perp_symbols: BTreeSet<String>,
    /// Held assets priced by their own oracle, carried in the registry.
    oracle_assets: BTreeSet<u32>,
    /// Held assets absent from the registry.
    unknown_assets: BTreeSet<u32>,
}

fn held_spot_pricing(state: &TraderStateResponse, metadata: &PhoenixMetadata) -> HeldSpotPricing {
    let mut held = HeldSpotPricing::default();
    for asset_index in state.held_spot_asset_indexes() {
        let params = metadata
            .spot_collateral_params()
            .iter()
            .find(|params| params.asset_index == asset_index);
        match params.map(|params| params.pricing.perp_symbol()) {
            Some(Some(symbol)) => {
                held.perp_symbols.insert(symbol.to_ascii_uppercase());
            }
            Some(None) => {
                held.oracle_assets.insert(asset_index);
            }
            None => {
                held.unknown_assets.insert(asset_index);
            }
        }
    }
    held
}

fn format_asset_indexes(assets: &BTreeSet<u32>) -> String {
    assets
        .iter()
        .map(|asset| format!("{asset:#x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Replace `metadata`'s spot collateral registry with a live one when the
/// trader holds oracle-priced collateral, or collateral the cached registry
/// does not know. The cached registry can be hours old, and an oracle-priced
/// asset's price lives in it. Fails closed when the refresh fails or a held
/// asset is still unknown afterwards. Returns whether a refresh ran.
async fn refresh_held_spot_pricing<F, Fut>(
    metadata: &mut PhoenixMetadata,
    state: &TraderStateResponse,
    fetch_live: F,
) -> Result<bool, VulcanError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<CollateralAssetsResponse, VulcanError>>,
{
    let held = held_spot_pricing(state, metadata);
    if held.oracle_assets.is_empty() && held.unknown_assets.is_empty() {
        return Ok(false);
    }
    let needing: BTreeSet<u32> = held
        .oracle_assets
        .union(&held.unknown_assets)
        .copied()
        .collect();
    let assets = fetch_live().await.map_err(|err| {
        VulcanError::api(
            "SPOT_ORACLE_REFRESH_FAILED",
            format!(
                "Could not refresh live prices for held spot collateral ({}); margin was not computed from cached prices: {}",
                format_asset_indexes(&needing),
                err.message
            ),
        )
    })?;
    metadata
        .apply_spot_collaterals(assets)
        .map_err(|e| VulcanError::api("SPOT_COLLATERAL_METADATA_INVALID", e))?;
    let unknown = held_spot_pricing(state, metadata).unknown_assets;
    if !unknown.is_empty() {
        return Err(VulcanError::api(
            "SPOT_COLLATERAL_ASSET_UNKNOWN",
            format!(
                "Held spot collateral is missing from the live collateral registry: {}",
                format_asset_indexes(&unknown)
            ),
        ));
    }
    Ok(true)
}

/// Symbols whose market prices the margin math needs: every market the trader
/// touches, plus the perp markets that price the trader's held spot
/// collateral (so SOL collateral is valued even without a SOL position).
fn symbols_needing_prices(state: &TraderStateResponse, metadata: &PhoenixMetadata) -> Vec<String> {
    let mut symbols = state.snapshot.referenced_symbols();
    symbols.extend(held_spot_pricing(state, metadata).perp_symbols);
    symbols
        .into_iter()
        .filter(|symbol| {
            !metadata.has_perp_asset_metadata(symbol) || metadata.get_index_price(symbol).is_none()
        })
        .collect()
}

/// Symbols that still block margin math after hydration: any referenced
/// market without perp metadata, and any market pricing held spot collateral
/// without an index price. Spot collateral is valued at the index price, so a
/// pricing market that only has a mark price is not usable.
fn symbols_missing_required_prices(
    state: &TraderStateResponse,
    metadata: &PhoenixMetadata,
) -> Vec<String> {
    let mut missing: BTreeSet<String> = state
        .snapshot
        .referenced_symbols()
        .into_iter()
        .filter(|symbol| !metadata.has_perp_asset_metadata(symbol))
        .collect();
    missing.extend(
        held_spot_pricing(state, metadata)
            .perp_symbols
            .into_iter()
            .filter(|symbol| {
                !metadata.has_perp_asset_metadata(symbol)
                    || metadata.get_index_price(symbol).is_none()
            }),
    );
    missing.into_iter().collect()
}

/// Market-stats update from the HTTP market view's prices. The view's
/// `spot_price` is the oracle index price; it is required because
/// `apply_market_stats` stores `oracle_price` as the index that values
/// perp-priced spot collateral, and the mark price must never stand in for it.
fn market_stats_update(
    symbol: &str,
    mark_price: Option<f64>,
    index_price: Option<f64>,
    mid_price: Option<f64>,
) -> Result<MarketStatsUpdate, String> {
    let positive = |price: Option<f64>| price.filter(|p| p.is_finite() && *p > 0.0);
    let mark_price = positive(mark_price).ok_or_else(|| "mark price unavailable".to_string())?;
    let index_price = positive(index_price).ok_or_else(|| "index price unavailable".to_string())?;
    Ok(MarketStatsUpdate {
        cumulative_funding_quote_lots_per_base_lot: None,
        symbol: symbol.to_string(),
        open_interest: 0.0,
        mark_price,
        mid_price,
        oracle_price: index_price,
        prev_day_mark_price: mark_price,
        day_volume_usd: 0.0,
        funding_rate: 0.0,
    })
}

async fn hydrate_metadata_for_trader_state(
    ctx: &AppContext,
    metadata: &mut PhoenixMetadata,
    state: &TraderStateResponse,
) -> Result<(), VulcanError> {
    refresh_held_spot_pricing(metadata, state, || ctx.fetch_live_spot_collaterals()).await?;
    let missing_symbols = symbols_needing_prices(state, metadata);

    let mut unresolved = Vec::new();
    for symbol in &missing_symbols {
        let view = match crate::commands::market::fetch_market_stats(ctx, symbol).await {
            Ok(view) => view,
            Err(err) => {
                unresolved.push(format!("{}: {}", symbol, err.message));
                continue;
            }
        };
        let market = &view.market;
        let stats = match market_stats_update(
            symbol,
            market.mark_price.as_ref().map(|p| p.price),
            market.spot_price.as_ref().map(|p| p.price),
            market.l2_orderbook.mid,
        ) {
            Ok(stats) => stats,
            Err(err) => {
                unresolved.push(format!("{}: {}", symbol, err));
                continue;
            }
        };
        if let Err(err) = metadata.apply_market_stats(&stats) {
            unresolved.push(format!("{}: {}", symbol, err));
        }
    }

    // The RPC fallback refreshes perp metadata and mark prices but carries no
    // index price, so it cannot satisfy a spot-collateral pricing market.
    let mut rpc_error = None;
    if !unresolved.is_empty() {
        if let Err(err) = ctx.hydrate_metadata_from_perp_asset_map_rpc(metadata).await {
            rpc_error = Some(err.to_string());
        }
    }

    let still_missing = symbols_missing_required_prices(state, metadata);
    if !still_missing.is_empty() {
        let mut message = format!(
            "Missing market metadata or index price for symbols: {}",
            still_missing.join(", ")
        );
        if !unresolved.is_empty() {
            message.push_str(&format!(" (API: {})", unresolved.join("; ")));
        }
        if let Some(rpc_error) = rpc_error {
            message.push_str(&format!(" (RPC fallback: {})", rpc_error));
        }
        return Err(VulcanError::api(
            "MARKET_METADATA_HYDRATION_FAILED",
            message,
        ));
    }

    Ok(())
}

/// Margin portfolio for one subaccount, with spot collateral valued from
/// `metadata`.
pub(crate) fn subaccount_portfolio(
    authority: &Pubkey,
    trader_pda_index: u8,
    subaccount: &SubaccountState,
    metadata: &PhoenixMetadata,
) -> TraderPortfolio {
    let mut portfolio = subaccount.to_trader_portfolio_with_metadata(metadata);
    portfolio.authority = *authority;
    portfolio.trader_pda_index = trader_pda_index;
    portfolio.trader_subaccount_index = subaccount.subaccount_index;
    portfolio.limit_orders = margin_limit_orders(subaccount);
    portfolio
}

/// phoenix-rise 0.17.0's `SubaccountState::to_trader_portfolio` reads an order
/// as a bid only when its side is "Buy", but `LimitOrder::side` holds "Bid" or
/// "Ask", so every bid was margined as an ask. Rebuild the orders here.
fn margin_limit_orders(subaccount: &SubaccountState) -> HashMap<String, Vec<MarginLimitOrder>> {
    let mut by_symbol: HashMap<String, Vec<MarginLimitOrder>> = HashMap::new();
    for ((symbol, _), order) in &subaccount.orders {
        let side =
            if order.side.eq_ignore_ascii_case("bid") || order.side.eq_ignore_ascii_case("buy") {
                MarginSide::Bid
            } else {
                MarginSide::Ask
            };
        by_symbol
            .entry(symbol.clone())
            .or_default()
            .push(MarginLimitOrder {
                price: Ticks::new(order.price_ticks.max(0) as u64),
                side,
                order_sequence_number: order.order_sequence_number,
                base_lot_size: BaseLots::new(order.size_remaining_lots),
                initial_trade_size: BaseLots::new(order.initial_size_lots),
                reduce_only: order.reduce_only,
                is_stop_loss: order.is_stop_loss,
            });
    }
    for orders in by_symbol.values_mut() {
        orders.sort_by_key(|order| order.order_sequence_number);
    }
    by_symbol
}

fn spot_collateral_balances(
    subaccount: &SubaccountState,
    margin: &TraderPortfolioMargin,
) -> Vec<SpotCollateralBalance> {
    let mut assets: Vec<_> = subaccount
        .spot_collaterals
        .values()
        .filter(|spot| spot.balance > 0)
        .collect();
    assets.sort_by_key(|spot| spot.asset_index);
    assets
        .into_iter()
        .map(|spot| {
            let valued = margin
                .spot_collaterals
                .iter()
                .find(|valued| valued.asset_index == spot.asset_index);
            let notional = valued.map(|v| v.notional).unwrap_or(QuoteLots::ZERO);
            let discounted = valued.map(|v| v.discounted).unwrap_or(QuoteLots::ZERO);
            SpotCollateralBalance {
                symbol: spot.symbol.clone(),
                asset_index: spot.asset_index,
                balance: UiDecimal::from_i64_with_decimals(
                    i64::try_from(spot.balance).unwrap_or(i64::MAX),
                    i8::try_from(spot.decimals).unwrap_or(i8::MAX),
                )
                .ui,
                value_usd: decimal_from_quote_lots(notional).ui,
                collateral_value_usd: decimal_from_quote_lots(discounted).ui,
                retained_bps: valued.map(|v| v.retained_bps.as_inner()).unwrap_or(0),
                priced: notional > QuoteLots::ZERO,
            }
        })
        .collect()
}

pub(crate) fn compute_trader_views_from_state(
    authority: &Pubkey,
    state: &TraderStateResponse,
    metadata: &PhoenixMetadata,
) -> Result<Vec<ComputedTraderView>, VulcanError> {
    let mut out = Vec::new();
    for subaccount in &state.snapshot.subaccounts {
        let sdk_subaccount = state
            .trader
            .subaccount(subaccount.subaccount_index)
            .ok_or_else(|| {
                VulcanError::api(
                    "TRADER_VIEW_COMPUTE_FAILED",
                    format!(
                        "Subaccount {} missing from SDK trader state",
                        subaccount.subaccount_index
                    ),
                )
            })?;
        let portfolio =
            subaccount_portfolio(authority, state.trader_pda_index, sdk_subaccount, metadata);
        let margin = portfolio
            .compute_margin(metadata)
            .map_err(|e| VulcanError::api("TRADER_VIEW_COMPUTE_FAILED", e.to_string()))?;
        let withdrawable = margin
            .calculate_withdrawable_collateral()
            .map_err(|e| VulcanError::api("TRADER_VIEW_COMPUTE_FAILED", format!("{e:?}")))?;
        let spot_collaterals = spot_collateral_balances(sdk_subaccount, &margin);
        let has_unpriced_spot = spot_collaterals.iter().any(|spot| !spot.priced);

        let capabilities = subaccount
            .capabilities
            .as_ref()
            .or(state.snapshot.capabilities.as_ref());
        let state_label = capabilities
            .map(|c| c.state.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let flags = capabilities.map(|c| c.flags).unwrap_or_default();
        let trader_key = TraderKey::new_with_idx(
            *authority,
            state.trader_pda_index,
            subaccount.subaccount_index,
        );
        let positions = compute_position_views(subaccount, &margin, metadata, has_unpriced_spot);
        let order_data = project_trader_state_order_data_for_subaccount(
            &state.snapshot,
            subaccount.subaccount_index,
            metadata,
        );
        let num_open_limit_orders = order_data.limit_orders.len();
        let num_open_conditional_orders = order_data.conditional_triggers.len();
        let last_deposit_slot = subaccount
            .cooldown_status
            .as_ref()
            .map(|s| s.last_deposit_slot)
            .unwrap_or_default();

        out.push(ComputedTraderView {
            flags,
            state: state_label.clone(),
            trader_key: trader_key.pda().to_string(),
            trader_pda_index: state.trader_pda_index,
            trader_subaccount_index: subaccount.subaccount_index,
            authority: authority.to_string(),
            collateral_balance: decimal_from_signed_quote_lots(margin.quote_lot_collateral),
            effective_collateral: decimal_from_signed_quote_lots(margin.effective_collateral()),
            effective_collateral_for_withdrawals: decimal_from_signed_quote_lots(
                margin.effective_collateral_for_withdrawals(),
            ),
            withdrawable_quote_collateral: decimal_from_quote_lots(QuoteLots::new(withdrawable)),
            spot_collateral_value: decimal_from_quote_lots(margin.discounted_spot_collateral()),
            spot_collaterals,
            unrealized_pnl: decimal_from_signed_quote_lots(margin.margin.unrealized_pnl),
            discounted_unrealized_pnl: decimal_from_signed_quote_lots(
                margin.margin.discounted_unrealized_pnl,
            ),
            unsettled_funding_owed: decimal_from_signed_quote_lots(margin.margin.unsettled_funding),
            accumulated_funding: decimal_from_signed_quote_lots(margin.margin.accumulated_funding),
            portfolio_value: decimal_from_signed_quote_lots(margin.portfolio_value()),
            maintenance_margin: decimal_from_quote_lots(margin.margin.maintenance_margin),
            cancel_margin: decimal_from_quote_lots(margin.margin.cancel_margin),
            initial_margin: decimal_from_quote_lots(margin.margin.initial_margin),
            initial_margin_for_withdrawals: decimal_from_quote_lots(
                margin.margin.initial_margin_for_withdrawals,
            ),
            risk_state: margin
                .risk_state()
                .map(|state| format!("{state:?}"))
                .unwrap_or_else(|e| format!("Unknown({e})")),
            risk_tier: margin
                .risk_tier()
                .map(|tier| format!("{tier:?}"))
                .unwrap_or_else(|e| format!("Unknown({e})")),
            positions,
            limit_orders: order_data.limit_orders,
            conditional_triggers: order_data.conditional_triggers,
            num_open_limit_orders,
            num_open_conditional_orders,
            maker_fee_override_multiplier: state.snapshot.maker_fee_override_multiplier,
            taker_fee_override_multiplier: state.snapshot.taker_fee_override_multiplier,
            max_positions: 0,
            last_deposit_slot,
            is_in_active_traders: !state_label.eq_ignore_ascii_case("cold"),
        });
    }

    out.sort_by_key(|view| view.trader_subaccount_index);
    Ok(out)
}

fn compute_position_views(
    subaccount: &TraderStateSubaccount,
    margin: &TraderPortfolioMargin,
    metadata: &PhoenixMetadata,
    has_unpriced_spot: bool,
) -> Vec<ComputedPositionView> {
    let mut out = Vec::new();
    for position in &subaccount.positions {
        let symbol_upper = position.symbol.to_ascii_uppercase();
        let market_margin = margin
            .positions
            .get(&position.symbol)
            .or_else(|| margin.positions.get(&symbol_upper));
        let position_margin = market_margin.map(|m| m.margin).unwrap_or_default();
        let position_size = metadata
            .get_perp_asset_metadata(&symbol_upper)
            .map(|asset| {
                decimal_from_signed_base_lots(
                    SignedBaseLots::new(position.base_lots()),
                    asset.base_lot_decimals(),
                )
            })
            .unwrap_or_else(|| UiDecimal::from_i64_with_decimals(position.base_lots(), 0));
        // Spot collateral without a price would be counted as zero, which
        // misstates the liquidation boundary; report none instead.
        let liquidation_price = if has_unpriced_spot {
            None
        } else {
            market_margin.and_then(|market_margin| {
                liquidation_price_decimal(margin, market_margin, metadata, &symbol_upper)
            })
        };

        out.push(ComputedPositionView {
            symbol: symbol_upper.clone(),
            position_size,
            virtual_quote_position: decimal_from_signed_quote_lots(SignedQuoteLots::new(
                parse_i64(&position.virtual_quote_position_lots),
            )),
            entry_price: price_decimal_from_str(&position.entry_price_usd),
            unrealized_pnl: decimal_from_signed_quote_lots(position_margin.unrealized_pnl),
            discounted_unrealized_pnl: decimal_from_signed_quote_lots(
                position_margin.discounted_unrealized_pnl,
            ),
            position_value: decimal_from_signed_quote_lots(position_margin.position_value),
            initial_margin: decimal_from_quote_lots(position_margin.initial_margin),
            maintenance_margin: decimal_from_quote_lots(position_margin.maintenance_margin),
            liquidation_price: liquidation_price
                .unwrap_or_else(|| UiDecimal::from_i64_with_decimals(-1, 0)),
            take_profit_price: first_trigger_price_decimal(
                metadata,
                &symbol_upper,
                &position.take_profit_triggers,
            )
            .or_else(|| {
                first_trigger_price_decimal(
                    metadata,
                    &symbol_upper,
                    &position.conditional_take_profit_triggers,
                )
            }),
            stop_loss_price: first_trigger_price_decimal(
                metadata,
                &symbol_upper,
                &position.stop_loss_triggers,
            )
            .or_else(|| {
                first_trigger_price_decimal(
                    metadata,
                    &symbol_upper,
                    &position.conditional_stop_loss_triggers,
                )
            }),
            unsettled_funding: decimal_from_signed_quote_lots(SignedQuoteLots::new(parse_i64(
                &position.unsettled_funding_quote_lots,
            ))),
            accumulated_funding: decimal_from_signed_quote_lots(SignedQuoteLots::new(parse_i64(
                &position.accumulated_funding_quote_lots,
            ))),
        });
    }
    out.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    out
}

/// Static (Hawkeye-compatible) liquidation boundary from the SDK. It reprices
/// spot collateral priced by the same market along with the position.
fn liquidation_price_decimal(
    margin: &TraderPortfolioMargin,
    market_margin: &MarketMargin,
    metadata: &PhoenixMetadata,
    symbol: &str,
) -> Option<UiDecimal> {
    let position = market_margin.position?;
    let asset = metadata.get_perp_asset_metadata(symbol)?;
    let calc = metadata.get_market_calculator(symbol)?;
    let ticks = static_liquidation_price_ticks(
        &StaticLiquidationPriceParams {
            position,
            limit_order_state: market_margin.limit_order_margin(),
            collateral_balance: margin.quote_lot_collateral,
            portfolio_unsettled_funding: margin.margin.unsettled_funding,
            portfolio_discounted_unrealized_pnl: margin.margin.discounted_unrealized_pnl,
            target_discounted_unrealized_pnl: market_margin.margin.discounted_unrealized_pnl,
            portfolio_maintenance_margin: margin.margin.maintenance_margin,
            target_maintenance_margin: market_margin.margin.maintenance_margin,
            spot_collaterals: &margin.spot_collaterals,
        },
        asset,
    )?;
    Some(price_decimal_from_f64(calc.ticks_to_price(ticks)))
}

fn count_open_limit_orders(subaccount: &TraderStateSubaccount) -> usize {
    subaccount
        .orders
        .iter()
        .map(|market_orders| {
            market_orders
                .orders
                .iter()
                .filter(|order| status_is_open(&order.status))
                .count()
        })
        .sum()
}

fn count_open_conditional_orders(subaccount: &TraderStateSubaccount) -> usize {
    let mut count = 0;
    for position in &subaccount.positions {
        count += count_open_trigger_rows(&position.take_profit_triggers);
        count += count_open_trigger_rows(&position.stop_loss_triggers);
        count += count_open_trigger_rows(&position.conditional_take_profit_triggers);
        count += count_open_trigger_rows(&position.conditional_stop_loss_triggers);
    }
    for triggers in &subaccount.triggers {
        count += count_open_trigger_rows(&triggers.take_profit_triggers);
        count += count_open_trigger_rows(&triggers.stop_loss_triggers);
        count += count_open_trigger_rows(&triggers.conditional_take_profit_triggers);
        count += count_open_trigger_rows(&triggers.conditional_stop_loss_triggers);
    }
    count
}

fn count_open_trigger_rows(rows: &[TraderStateTriggerRow]) -> usize {
    rows.iter()
        .filter(|row| status_is_open(&row.status))
        .count()
}

fn first_trigger_price_decimal(
    metadata: &PhoenixMetadata,
    symbol: &str,
    rows: &[TraderStateTriggerRow],
) -> Option<UiDecimal> {
    let calc = metadata.get_market_calculator(symbol)?;
    rows.iter()
        .filter(|row| status_is_open(&row.status))
        .find_map(|row| {
            let ticks = parse_open_u64(&row.trigger.trigger_price_ticks)?;
            Some(price_decimal_from_f64(
                calc.ticks_to_price(Ticks::new(ticks)),
            ))
        })
}

fn price_decimal_from_str(value: &str) -> UiDecimal {
    value
        .parse::<f64>()
        .ok()
        .map(price_decimal_from_f64)
        .unwrap_or_else(|| UiDecimal::from_i64_with_decimals(0, 6))
}

fn price_decimal_from_f64(value: f64) -> UiDecimal {
    if !value.is_finite() {
        return UiDecimal::from_i64_with_decimals(-1, 0);
    }
    let scaled = value * 1_000_000.0;
    if scaled > i64::MAX as f64 || scaled < i64::MIN as f64 {
        return UiDecimal::from_i64_with_decimals(-1, 0);
    }
    UiDecimal::from_i64_with_decimals(scaled.round() as i64, 6)
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_rise::api::ExchangeView;
    use phoenix_rise::types::prelude::{
        AuthoritySetView, CollateralAssetMetadata, CollateralAssetsResponse, ExchangeKeysView,
        ExchangeLeverageTier, ExchangeMarketConfig, ExchangeRiskFactors, JsSafeU64, MarketStatus,
        SpotAssetConfig, SpotOraclePriceView,
    };

    const SOL_ASSET_INDEX: u32 = 0xffff_0000;
    const CAPABILITIES: &str = r#"{"flags":0,"state":"hot","capabilities":{"placeLimitOrder":{},"placeMarketOrder":{},"riskIncreasingTrade":{},"riskReducingTrade":{},"depositCollateral":{},"withdrawCollateral":{}}}"#;

    fn authority() -> Pubkey {
        Pubkey::new_from_array([7; 32])
    }

    fn state_from_json(subaccounts: &str) -> TraderStateResponse {
        let json = format!(
            r#"{{"authority":"{}","traderPdaIndex":0,"slot":123,"slotIndex":0,
                "snapshot":{{"version":1,"capabilities":{CAPABILITIES},
                "makerFeeOverrideMultiplier":1.0,"takerFeeOverrideMultiplier":1.0,
                "subaccounts":{subaccounts}}}}}"#,
            authority()
        );
        let response: SdkTraderStateResponse =
            serde_json::from_str(&json).expect("SDK trader-state fixture should deserialize");
        TraderStateResponse::from_sdk(authority(), response)
    }

    fn position_json(symbol: &str, base_lots: i64, virtual_quote_lots: i64, extra: &str) -> String {
        format!(
            r#"{{"symbol":"{symbol}","positionSequenceNumber":"1","basePositionLots":"{base_lots}",
                "entryPriceTicks":"5000","entryPriceUsd":"50","virtualQuotePositionLots":"{virtual_quote_lots}",
                "unsettledFundingQuoteLots":"0","accumulatedFundingQuoteLots":"0"{extra}}}"#
        )
    }

    fn mixed_state() -> TraderStateResponse {
        let conditional_sl = r#","conditionalStopLossTriggers":[{"conditionalStopLossId":"csl-1-0-lt","status":"active",
            "trigger":{"triggerPriceTicks":"90","executionPriceTicks":"90","side":"bid","kind":"stopLoss",
            "maxSizeLots":"7","fillableSizeLots":"7","filledSizeLots":"0","usePercent":false,"percent":0}}]"#;
        state_from_json(&format!(
            r#"[{{"subaccountIndex":0,"sequence":1,"collateral":"1000000","positions":[{}]}},
               {{"subaccountIndex":1,"sequence":1,"collateral":"500000","positions":[{}],
                 "orders":[{{"symbol":"BTC","orders":[{{"orderSequenceNumber":"42","side":"ask","orderType":"limit",
                   "priceTicks":"1000","priceUsd":"10","sizeRemainingLots":"5","initialSizeLots":"5",
                   "reduceOnly":false,"status":"open"}}]}}],
                 "triggers":[{{"symbol":"ETH","takeProfitTriggers":[{{"takeProfitId":"ctp-2-0-gt","status":"active",
                   "trigger":{{"triggerPriceTicks":"120","executionPriceTicks":"120","side":"ask","kind":"takeProfit"}}}}]}}]}}]"#,
            position_json("SOL", 10, -500_000, ""),
            position_json("SOL", -7, 350_000, conditional_sl),
        ))
    }

    /// SOL market: one base lot is 0.001 SOL (1e6 lamports); 5000 ticks of 10
    /// quote lots per base lot is $50 per SOL.
    fn sol_market() -> ExchangeMarketConfig {
        let tier = |max_leverage: f64, max_size_base_lots: u64| ExchangeLeverageTier {
            max_leverage,
            max_size_base_lots,
            limit_order_risk_factor: 50.0,
            limit_order_risk_factor_bps: Some(5_000),
        };
        ExchangeMarketConfig {
            symbol: "SOL".to_string(),
            display_name: None,
            asset_id: 1,
            market_status: MarketStatus::Active,
            metadata: None,
            market_pubkey: "market".to_string(),
            spline_pubkey: "spline".to_string(),
            tick_size: 10,
            base_lots_decimals: 3,
            taker_fee: 0.0,
            maker_fee: 0.0,
            leverage_tiers: vec![
                tier(20.0, 1_000_000),
                tier(10.0, 2_000_000),
                tier(5.0, 3_000_000),
                tier(2.0, 4_000_000),
            ],
            risk_factors: ExchangeRiskFactors {
                maintenance: 50.0,
                maintenance_bps: Some(5_000),
                backstop: 20.0,
                backstop_bps: Some(2_000),
                high_risk: 10.0,
                high_risk_bps: Some(1_000),
                upnl: 100.0,
                upnl_bps: Some(10_000),
                upnl_for_withdrawals: 100.0,
                upnl_for_withdrawals_bps: Some(10_000),
                cancel_order: 70.0,
                cancel_order_bps: Some(7_000),
            },
            funding_interval_seconds: 3_600,
            funding_period_seconds: 86_400,
            max_funding_rate_per_interval: 0.0,
            open_interest_cap_base_lots: 1_000_000_000_u64.into(),
            max_liquidation_size_base_lots: 10_000_u64.into(),
            isolated_only: false,
            stats_snapshot: None,
        }
    }

    fn metadata(with_spot_registry: bool) -> PhoenixMetadata {
        let authorities = AuthoritySetView {
            root_authority: "root".to_string(),
            risk_authority: "risk".to_string(),
            market_authority: "market-authority".to_string(),
            oracle_authority: "oracle".to_string(),
        };
        let mut metadata = PhoenixMetadata::new(ExchangeView {
            keys: ExchangeKeysView {
                program_id: None,
                global_config: "global-config".to_string(),
                current_authorities: authorities.clone(),
                pending_authorities: authorities,
                canonical_mint: "mint".to_string(),
                global_vault: "vault".to_string(),
                perp_asset_map: "perp-map".to_string(),
                global_trader_index: vec!["gti".to_string()],
                active_trader_buffer: vec!["atb".to_string()],
                withdraw_queue: "withdraw-queue".to_string(),
            },
            markets: [("SOL".to_string(), sol_market())].into_iter().collect(),
        });
        if with_spot_registry {
            metadata
                .apply_spot_collaterals(registry(vec![sol_asset()]))
                .expect("SOL spot registry applies");
        }
        metadata
    }

    fn hydrate_sol(metadata: &mut PhoenixMetadata) {
        metadata
            .apply_market_stats(&MarketStatsUpdate {
                cumulative_funding_quote_lots_per_base_lot: None,
                symbol: "SOL".to_string(),
                open_interest: 0.0,
                mark_price: 50.0,
                mid_price: Some(50.0),
                oracle_price: 50.0,
                prev_day_mark_price: 50.0,
                day_volume_usd: 0.0,
                funding_rate: 0.0,
            })
            .expect("SOL stats apply");
    }

    /// 0 USDC and 2 SOL of native collateral backing a 0.1 SOL long entered
    /// at the $50 mark.
    fn sol_only_state() -> TraderStateResponse {
        state_from_json(&format!(
            r#"[{{"subaccountIndex":0,"sequence":1,"collateral":"0",
                 "spotCollaterals":[{{"assetIndex":{SOL_ASSET_INDEX},"symbol":"SOL","balance":"2000000000","decimals":9}}],
                 "positions":[{}]}}]"#,
            position_json("SOL", 100, -5_000_000, ""),
        ))
    }

    const JITOSOL_ASSET_INDEX: u32 = 5;
    const CBBTC_ASSET_INDEX: u32 = 6;

    fn registry(assets: Vec<CollateralAssetMetadata>) -> CollateralAssetsResponse {
        CollateralAssetsResponse { slot: None, assets }
    }

    fn spot_asset(
        asset_index: u32,
        symbol: &str,
        perp_asset_index: Option<u32>,
        perp_market_symbol: Option<&str>,
        oracle_price: Option<SpotOraclePriceView>,
    ) -> CollateralAssetMetadata {
        CollateralAssetMetadata {
            metadata: None,
            asset_index: i64::from(asset_index),
            symbol: symbol.to_string(),
            decimals: 9,
            spot: Some(SpotAssetConfig {
                is_active: true,
                mint: None,
                perp_asset_index,
                perp_market_symbol: perp_market_symbol.map(str::to_string),
                max_per_trader_balance: JsSafeU64::from(1_000_000_000_000),
                max_global_balance: JsSafeU64::from(1_000_000_000_000),
                curr_global_balance: JsSafeU64::from(0),
                min_margin_discount_bps: 500,
                max_margin_discount_bps: 2_000,
                max_liquidation_discount_bps: 0,
                min_liquidation_slippage_bps: 0,
                max_liquidation_size: JsSafeU64::from(1_000_000_000),
                oracle_price,
            }),
        }
    }

    fn sol_asset() -> CollateralAssetMetadata {
        spot_asset(SOL_ASSET_INDEX, "SOL", Some(1), None, None)
    }

    /// JitoSOL priced by its own oracle: one base lot is 0.001 JitoSOL, so
    /// `ticks` of 10 quote lots per base lot is `ticks / 100` dollars.
    fn jitosol_asset(ticks: u64) -> CollateralAssetMetadata {
        spot_asset(
            JITOSOL_ASSET_INDEX,
            "JITOSOL",
            None,
            None,
            Some(SpotOraclePriceView {
                ticks: JsSafeU64::from(ticks),
                tick_size: JsSafeU64::from(10),
                base_lot_decimals: 3,
                last_update_slot: None,
                last_update_timestamp: None,
                stale_threshold_slots: None,
                hard_stale_multiplier: None,
            }),
        )
    }

    /// cbBTC priced by the BTC perp, which this exchange fixture has no
    /// metadata or index price for.
    fn cbbtc_asset() -> CollateralAssetMetadata {
        spot_asset(CBBTC_ASSET_INDEX, "CBBTC", Some(2), Some("BTC"), None)
    }

    fn metadata_with_registry(assets: Vec<CollateralAssetMetadata>) -> PhoenixMetadata {
        let mut metadata = metadata(false);
        metadata
            .apply_spot_collaterals(registry(assets))
            .expect("spot registry applies");
        metadata
    }

    /// Spot balances (asset index, symbol, native units) with no positions.
    fn spot_state(balances: &[(u32, &str, u64)]) -> TraderStateResponse {
        let spots: Vec<String> = balances
            .iter()
            .map(|(asset_index, symbol, balance)| {
                format!(
                    r#"{{"assetIndex":{asset_index},"symbol":"{symbol}","balance":"{balance}","decimals":9}}"#
                )
            })
            .collect();
        state_from_json(&format!(
            r#"[{{"subaccountIndex":0,"sequence":1,"collateral":"0","spotCollaterals":[{}]}}]"#,
            spots.join(",")
        ))
    }

    #[tokio::test]
    async fn held_oracle_collateral_is_repriced_from_a_live_registry() {
        // The cached registry still prices JitoSOL at $60; it is now $50.
        let state = spot_state(&[(JITOSOL_ASSET_INDEX, "JITOSOL", 2_000_000_000)]);
        let mut metadata = metadata_with_registry(vec![sol_asset(), jitosol_asset(6_000)]);
        let fetches = std::cell::Cell::new(0);

        let refreshed = refresh_held_spot_pricing(&mut metadata, &state, || async {
            fetches.set(fetches.get() + 1);
            Ok(registry(vec![sol_asset(), jitosol_asset(5_000)]))
        })
        .await
        .unwrap();

        assert!(refreshed);
        assert_eq!(fetches.get(), 1);
        let views = compute_trader_views_from_state(&authority(), &state, &metadata).unwrap();
        assert_eq!(views[0].spot_collaterals[0].value_usd, "100.000000");
    }

    #[tokio::test]
    async fn held_oracle_collateral_fails_closed_when_live_refresh_fails() {
        let state = spot_state(&[(JITOSOL_ASSET_INDEX, "JITOSOL", 2_000_000_000)]);
        let mut metadata = metadata_with_registry(vec![sol_asset(), jitosol_asset(6_000)]);

        let err = refresh_held_spot_pricing(&mut metadata, &state, || async {
            Err(VulcanError::api("SPOT_ORACLE_REFRESH_FAILED", "timeout"))
        })
        .await
        .unwrap_err();

        assert_eq!(err.code, "SPOT_ORACLE_REFRESH_FAILED");
    }

    #[tokio::test]
    async fn perp_priced_or_unheld_oracle_collateral_skips_live_refresh() {
        // SOL is perp-priced; the JitoSOL row has a zero balance.
        let state = spot_state(&[
            (SOL_ASSET_INDEX, "SOL", 1_000_000_000),
            (JITOSOL_ASSET_INDEX, "JITOSOL", 0),
        ]);
        let mut metadata = metadata_with_registry(vec![sol_asset(), jitosol_asset(6_000)]);
        let fetches = std::cell::Cell::new(0);

        let refreshed = refresh_held_spot_pricing(&mut metadata, &state, || async {
            fetches.set(fetches.get() + 1);
            Ok(registry(vec![]))
        })
        .await
        .unwrap();

        assert!(!refreshed);
        assert_eq!(fetches.get(), 0);
    }

    #[tokio::test]
    async fn held_asset_unknown_to_cached_registry_is_refreshed_or_fails_closed() {
        let state = spot_state(&[(JITOSOL_ASSET_INDEX, "JITOSOL", 1_000_000_000)]);

        let mut found = metadata_with_registry(vec![sol_asset()]);
        let refreshed = refresh_held_spot_pricing(&mut found, &state, || async {
            Ok(registry(vec![sol_asset(), jitosol_asset(5_000)]))
        })
        .await
        .unwrap();
        assert!(refreshed);
        assert!(held_spot_pricing(&state, &found).unknown_assets.is_empty());

        let mut still_unknown = metadata_with_registry(vec![sol_asset()]);
        let err = refresh_held_spot_pricing(&mut still_unknown, &state, || async {
            Ok(registry(vec![sol_asset()]))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, "SPOT_COLLATERAL_ASSET_UNKNOWN");
    }

    #[test]
    fn unheld_collateral_without_index_price_does_not_block_held_sol() {
        let state = sol_only_state();
        let mut metadata = metadata_with_registry(vec![sol_asset(), cbbtc_asset()]);
        hydrate_sol(&mut metadata);

        assert!(metadata.get_index_price("BTC").is_none());
        assert!(symbols_needing_prices(&state, &metadata).is_empty());
        assert!(symbols_missing_required_prices(&state, &metadata).is_empty());
        let views = compute_trader_views_from_state(&authority(), &state, &metadata).unwrap();
        assert_eq!(views[0].spot_collaterals[0].value_usd, "100.000000");
    }

    #[test]
    fn trader_state_find_position_can_target_subaccount() {
        let state = mixed_state();
        let (_, cross_position) = state
            .find_position_in_subaccount(0, "SOL")
            .expect("cross SOL position");
        let (_, isolated_position) = state
            .find_position_in_subaccount(1, "SOL")
            .expect("isolated SOL position");

        assert_eq!(cross_position.base_lots(), 10);
        assert_eq!(isolated_position.base_lots(), -7);
    }

    #[test]
    fn trader_state_referenced_symbols_includes_orders_and_triggers() {
        let state = mixed_state();
        let symbols: Vec<_> = state.snapshot.referenced_symbols().into_iter().collect();

        assert_eq!(symbols, vec!["BTC", "ETH", "SOL"]);
    }

    #[test]
    fn sweep_blocker_detects_open_order_like_rows() {
        let state = mixed_state();
        let subaccount = state.find_subaccount(1).expect("subaccount");

        assert_eq!(
            subaccount.sweep_blocker(Some("SOL")),
            Some("subaccount has open limit or conditional orders".to_string())
        );
    }

    #[test]
    fn sdk_conditional_trigger_keeps_sizes_for_order_projection() {
        let state = mixed_state();
        let (_, position) = state.find_position_in_subaccount(1, "SOL").unwrap();
        let row = &position.conditional_stop_loss_triggers[0];

        assert_eq!(row.conditional_stop_loss_id.as_deref(), Some("csl-1-0-lt"));
        assert_eq!(row.trigger.max_size_lots.as_deref(), Some("7"));
        assert_eq!(row.trigger.use_percent, Some(false));
    }

    #[test]
    fn sol_only_collateral_backs_margin_with_zero_usdc() {
        let state = sol_only_state();
        let mut metadata = metadata(true);
        hydrate_sol(&mut metadata);

        let views = compute_trader_views_from_state(&authority(), &state, &metadata).unwrap();
        let view = &views[0];

        assert_eq!(view.collateral_balance.value, 0);
        // A quote-only portfolio would report zero effective collateral here.
        assert!(view.spot_collateral_value.value > 0);
        assert_eq!(
            view.effective_collateral.value,
            view.spot_collateral_value.value
        );
        assert_eq!(view.spot_collaterals.len(), 1);
        let sol = &view.spot_collaterals[0];
        assert_eq!(sol.symbol, "SOL");
        assert_eq!(sol.balance, "2.000000000");
        assert_eq!(sol.value_usd, "100.000000");
        assert!(sol.priced);
        assert!(sol.retained_bps > 0 && sol.retained_bps < 10_000);
        // Spot collateral never raises the USDC payout.
        assert_eq!(view.withdrawable_quote_collateral.value, 0);
        // Portfolio value counts the undiscounted SOL notional.
        assert_eq!(view.portfolio_value.ui, "100.000000");
    }

    #[test]
    fn liquidation_price_counts_sol_collateral_repriced_with_the_market() {
        let state = sol_only_state();
        let mut metadata = metadata(true);
        hydrate_sol(&mut metadata);

        let views = compute_trader_views_from_state(&authority(), &state, &metadata).unwrap();
        let liquidation: f64 = views[0].positions[0].liquidation_price.ui.parse().unwrap();

        // Both the long and the SOL collateral lose value as SOL falls, so the
        // boundary sits strictly between zero and the $50 mark.
        assert!(liquidation > 0.0 && liquidation < 50.0, "{liquidation}");
    }

    #[test]
    fn unpriced_spot_collateral_reports_no_liquidation_price() {
        let state = sol_only_state();
        // No spot registry: the SOL balance cannot be valued.
        let mut metadata = metadata(false);
        hydrate_sol(&mut metadata);

        let views = compute_trader_views_from_state(&authority(), &state, &metadata).unwrap();
        let view = &views[0];

        assert!(!view.spot_collaterals[0].priced);
        assert_eq!(view.spot_collaterals[0].collateral_value_usd, "0.000000");
        assert_eq!(view.positions[0].liquidation_price.ui, "-1");
    }

    #[test]
    fn spot_pricing_market_is_hydrated_without_a_position_in_it() {
        let state = state_from_json(&format!(
            r#"[{{"subaccountIndex":0,"sequence":1,"collateral":"0",
                 "spotCollaterals":[{{"assetIndex":{SOL_ASSET_INDEX},"symbol":"SOL","balance":"1000000000","decimals":9}}]}}]"#
        ));
        let mut metadata = metadata(true);

        assert_eq!(symbols_needing_prices(&state, &metadata), vec!["SOL"]);
        hydrate_sol(&mut metadata);
        assert!(symbols_needing_prices(&state, &metadata).is_empty());
    }

    #[test]
    fn spot_collateral_is_valued_at_index_not_mark() {
        // SOL mark $60 above a $50 index: Rise values the 2 SOL at the index.
        let state = sol_only_state();
        let mut metadata = metadata(true);
        let stats = market_stats_update("SOL", Some(60.0), Some(50.0), Some(60.0)).unwrap();
        metadata.apply_market_stats(&stats).unwrap();

        let views = compute_trader_views_from_state(&authority(), &state, &metadata).unwrap();

        assert_eq!(views[0].spot_collaterals[0].value_usd, "100.000000");
    }

    #[test]
    fn market_stats_without_index_price_never_substitute_mark() {
        assert_eq!(
            market_stats_update("SOL", Some(60.0), None, Some(60.0)).unwrap_err(),
            "index price unavailable"
        );
        assert_eq!(
            market_stats_update("SOL", Some(60.0), Some(0.0), None).unwrap_err(),
            "index price unavailable"
        );
    }

    #[test]
    fn rpc_fallback_leaves_spot_pricing_market_without_index_price() {
        // The PerpAssetMap has the mark but not the oracle median, so an
        // RPC-only SOL market must stay unpriced for spot collateral.
        let state = sol_only_state();
        let mut hydrated = metadata(true);
        hydrate_sol(&mut hydrated);
        let sol = hydrated.get_perp_asset_metadata("SOL").unwrap().clone();
        let mut metadata = metadata(true);

        crate::context::apply_rpc_perp_metadata(&mut metadata, sol);

        assert!(metadata.has_perp_asset_metadata("SOL"));
        assert!(metadata.get_index_price("SOL").is_none());
        assert_eq!(
            symbols_missing_required_prices(&state, &metadata),
            vec!["SOL"]
        );
    }

    #[test]
    fn position_market_needs_no_index_price_without_spot_collateral() {
        let state = state_from_json(&format!(
            r#"[{{"subaccountIndex":0,"sequence":1,"collateral":"1000000","positions":[{}]}}]"#,
            position_json("SOL", 100, -5_000_000, ""),
        ));
        let mut hydrated = metadata(true);
        hydrate_sol(&mut hydrated);
        let sol = hydrated.get_perp_asset_metadata("SOL").unwrap().clone();
        let mut metadata = metadata(true);

        assert_eq!(
            symbols_missing_required_prices(&state, &metadata),
            vec!["SOL"]
        );
        crate::context::apply_rpc_perp_metadata(&mut metadata, sol);
        assert!(symbols_missing_required_prices(&state, &metadata).is_empty());
    }

    #[test]
    fn bid_orders_are_margined_as_bids() {
        let state = state_from_json(
            r#"[{"subaccountIndex":0,"sequence":1,"collateral":"1000000",
                 "orders":[{"symbol":"SOL","orders":[{"orderSequenceNumber":"9","side":"bid","orderType":"limit",
                   "priceTicks":"4000","priceUsd":"40","sizeRemainingLots":"5","initialSizeLots":"5",
                   "reduceOnly":false,"status":"open"}]}]}]"#,
        );
        let subaccount = state.trader.subaccount(0).unwrap();

        let portfolio = subaccount_portfolio(&authority(), 0, subaccount, &metadata(true));

        assert_eq!(portfolio.limit_orders["SOL"][0].side, MarginSide::Bid);
    }
}
