//! Margin subcommand definitions.

use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum MarginCommand {
    /// Show cross-margin health, equity, maintenance margin, available balance
    Status,

    /// List accepted collateral assets with caps, discounts and pricing
    Assets,

    /// Deposit collateral (USDC, native SOL, or an accepted SPL asset)
    Deposit {
        /// Amount in token units of --asset (e.g. 100 USDC, 0.5 SOL)
        amount: f64,
        /// Collateral asset symbol (see `vulcan margin assets`)
        #[arg(long, default_value = "USDC")]
        asset: String,
        /// Subaccount to credit (0 = cross-margin)
        #[arg(long, default_value_t = 0)]
        subaccount: u8,
    },

    /// Withdraw collateral (USDC, native SOL, or an accepted SPL asset)
    Withdraw {
        /// Amount in token units of --asset
        amount: f64,
        /// Collateral asset symbol (see `vulcan margin assets`)
        #[arg(long, default_value = "USDC")]
        asset: String,
        /// Subaccount to withdraw from (0 = cross-margin)
        #[arg(long, default_value_t = 0)]
        subaccount: u8,
        /// USDC only: submit just the queued withdrawal request. Finish with
        /// `vulcan margin withdraw-complete` once it is processed.
        #[arg(long)]
        queued: bool,
    },

    /// Convert a processed queued USDC withdrawal back to USDC
    WithdrawComplete {
        /// USDC amount to convert; defaults to the wallet's whole Phoenix
        /// collateral token balance
        amount: Option<f64>,
    },

    /// Sync a spot asset and withdraw any uncounted excess back to the wallet
    SweepExcess {
        /// Spot collateral asset symbol (e.g. SOL)
        #[arg(long)]
        asset: String,
        /// Subaccount to sweep (0 = cross-margin)
        #[arg(long, default_value_t = 0)]
        subaccount: u8,
    },

    /// Swap one collateral asset for another inside cross margin
    Swap {
        /// Asset to sell (e.g. USDC, SOL, cbBTC)
        #[arg(long)]
        from: String,
        /// Asset to buy
        #[arg(long)]
        to: String,
        /// Exact input amount in token units of --from
        #[arg(long)]
        amount: f64,
        /// Subaccount (swaps are supported on cross-margin, 0, only)
        #[arg(long, default_value_t = 0)]
        subaccount: u8,
        /// Slippage tolerance in bps (server maximum applies)
        #[arg(long)]
        slippage_bps: Option<u16>,
        /// Priority fee in micro-lamports per compute unit
        #[arg(long)]
        priority_fee: Option<u64>,
    },

    /// Transfer collateral between subaccounts
    Transfer {
        /// Amount in token units of --asset
        amount: f64,
        /// Source subaccount index (0 = cross-margin)
        #[arg(long)]
        from: u8,
        /// Destination subaccount index
        #[arg(long)]
        to: u8,
        /// Collateral asset symbol
        #[arg(long, default_value = "USDC")]
        asset: String,
    },

    /// Sweep all collateral (USDC and spot) from a child subaccount back to cross-margin
    TransferChildToParent {
        /// Child subaccount index to sweep
        #[arg(long)]
        child: u8,
        /// Do not cover a negative child quote balance from cross-margin
        /// (spot collateral then stays in the child)
        #[arg(long)]
        no_cover_debt: bool,
        /// Skip the parent ReallocTrader (for sweeps during exchange maintenance)
        #[arg(long)]
        skip_realloc_trader: bool,
    },

    /// Sync parent state to child subaccount
    SyncParentToChild {
        /// Child subaccount index
        #[arg(long)]
        child: u8,
    },

    /// Show leverage tier schedule for a market
    LeverageTiers {
        /// Market symbol (e.g., SOL)
        symbol: String,
    },

    /// Add collateral to an isolated position by symbol
    AddCollateral {
        /// Market symbol (e.g., SOL)
        symbol: String,
        /// Amount in token units of --asset
        amount: f64,
        /// Collateral asset symbol
        #[arg(long, default_value = "USDC")]
        asset: String,
    },
}
