---
name: vulcan-margin-operations
version: 1.0.0
description: "Collateral assets, deposits and withdrawals (USDC, SOL, SPL), queued withdrawals, collateral swaps, transfers, isolated margin, and leverage tiers."
metadata:
  openclaw:
    category: "finance"
  requires:
    bins: ["vulcan"]
    skills: ["vulcan"]
---

# vulcan-margin-operations

Use this skill for:
- Listing accepted collateral assets, caps and discounts
- Depositing and withdrawing USDC, native SOL, or accepted SPL collateral
- Queued USDC withdrawals and sweeping uncounted spot excess
- Swapping collateral inside cross margin
- Transferring between cross-margin and isolated subaccounts
- Adding collateral to isolated positions
- Checking leverage tiers

Amounts are always in token units of `asset` (default `USDC`), for example `0.5` SOL. Vulcan converts them to native units exactly and rejects amounts with more decimals than the asset has (`AMOUNT_PRECISION_EXCEEDED`).

## Check Margin Status

```
vulcan_margin_status → {}
```

Key fields: collateral_balance, effective_collateral, spot_collateral_value, spot_collaterals, total_unrealized_pnl, risk_state, available_to_withdraw.

`collateral_balance` is USDC only. Spot collateral (for example SOL) counts toward `effective_collateral` at a discount and is listed in `spot_collaterals` with its token balance, USD value, margin value and `max_withdrawable`. A spot asset with `priced: false` adds no margin, and positions then show a liquidation price of `-1` (unknown).

## List Collateral Assets

```
vulcan_margin_assets → {}
```

One row per accepted asset: kind (`usdc`, `native_sol`, `spl`), decimals, current LTV, per-trader cap, global cap/balance/remaining, `new_trader_headroom`, pricing source and `is_active`. Use the `symbol` from this list as `asset` everywhere below.

## Deposit

```
vulcan_margin_deposit → { amount: 100.0, acknowledged: true }                 # USDC
vulcan_margin_deposit → { amount: 0.5, asset: "SOL", acknowledged: true }     # native SOL
vulcan_margin_deposit → { amount: 0.5, asset: "SOL", subaccount: 1, acknowledged: true }
```

Check the wallet with `vulcan_wallet_balance` first. Guards:
- Spot deposits must fit the cap headroom (per-trader and global). Above it the deposit fails with `SPOT_COLLATERAL_CAP_EXCEEDED` (the result shows `headroom_atoms`) rather than landing as excess that backs no margin.
- Native SOL deposits keep 0.01 SOL in the wallet for fees (`INSUFFICIENT_WALLET_BALANCE`).
- Inactive assets fail with `COLLATERAL_ASSET_INACTIVE`.

## Withdraw

```
vulcan_margin_withdraw → { amount: 50.0, acknowledged: true }                 # USDC, instant
vulcan_margin_withdraw → { amount: 0.25, asset: "SOL", acknowledged: true }
```

- USDC: check `available_to_withdraw` first. Spot collateral backs margin but never raises the USDC you can withdraw.
- Spot assets: the amount must not exceed that asset's `max_withdrawable` (`INSUFFICIENT_WITHDRAWABLE`).
- A withdrawal cannot put the account into HighRisk.

### Queued USDC withdrawals

If instant withdrawals are paused the call fails with `INSTANT_WITHDRAWALS_UNAVAILABLE`. Vulcan never queues on its own; ask the user, then:

```
vulcan_margin_withdraw → { amount: 50.0, queued: true, acknowledged: true }   # request only
vulcan_margin_withdraw_complete → { acknowledged: true }                      # after processing
```

`withdraw_complete` converts the processed withdrawal tokens in the wallet back to USDC. Without `amount` it converts the whole balance; with nothing to convert it fails with `NOTHING_TO_COMPLETE`, so wait and retry.

## Sweep Spot Excess

Tokens above the cap sit in the account uncounted. Sync and return them to the wallet:

```
vulcan_margin_sweep_excess → { asset: "SOL", acknowledged: true }
```

## Swap Collateral

Cross margin (subaccount 0) only:

```
vulcan_margin_swap → { from_asset: "USDC", to_asset: "SOL", amount: 25.0, slippage_bps: 50, acknowledged: true }
```

Before signing, Vulcan checks that the server quote debits no more than `amount`, that `min_amount_out` honours `slippage_bps` (`SWAP_SLIPPAGE_EXCEEDED`), runs a margin and output-cap preflight (`SWAP_PREFLIGHT_REJECTED`), and inspects every instruction of the server-built transaction, including lookup-table accounts, so it holds only compute budget, staging, and one Phoenix swap matching the quote (`SWAP_TX_INVALID`). Any failure means nothing was signed. `priority_fee_micro_lamports` sets a priority fee. Report `expected_amount_out`, `min_amount_out`, `price_impact_bps` and the signature.

## Transfer Between Subaccounts

Transfer from cross-margin (subaccount 0) to isolated (subaccount 1+), in USDC or a spot asset:

```
vulcan_margin_transfer → {
  from_subaccount: 0,
  to_subaccount: 1,
  amount: 50.0,
  asset: "USDC",
  acknowledged: true
}
```

## Add Collateral to Isolated Position

Shorthand for transferring from cross-margin to the isolated subaccount holding a position:

```
vulcan_margin_add_collateral → { symbol: "SOL", amount: 25.0, acknowledged: true }
vulcan_margin_add_collateral → { symbol: "SOL", amount: 0.2, asset: "SOL", acknowledged: true }
```

## Sweep Child to Cross-Margin

Move all collateral, USDC and spot, from an isolated subaccount back to cross-margin:

```
vulcan_margin_transfer_child_to_parent → { child_subaccount: 1, acknowledged: true }
```

If the child's USDC balance is negative and it holds spot collateral, Vulcan first covers the debt from cross-margin USDC (`quote_debt_covered` in the result). With `cover_debt: false`, or when cross-margin cannot cover it, the call fails with `SWEEP_BLOCKED` and the reason. `skip_realloc_trader: true` skips the parent account realloc, for sweeps during exchange maintenance.

## Sync Parent to Child

Sync parent (cross-margin) state to a child subaccount:

```
vulcan_margin_sync_parent_to_child → { child_subaccount: 1, acknowledged: true }
```

## Leverage Tiers

Check max leverage for different position sizes:

```
vulcan_margin_leverage_tiers → { symbol: "SOL" }
```

Returns a tiered schedule — larger positions get lower max leverage.
