//! History subcommand definitions.

use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum HistoryCommand {
    /// Past trade/fill history
    Trades {
        /// Filter by market symbol
        #[arg(long)]
        symbol: Option<String>,
        /// Max results to return
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
    },

    /// Past order history
    Orders {
        /// Filter by market symbol
        #[arg(long)]
        symbol: Option<String>,
        /// Max results to return
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
    },

    /// Deposit/withdrawal history
    Collateral {
        /// Max results to return
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
    },

    /// Lifetime deposit/withdrawal totals per collateral asset
    CollateralTotals,

    /// Liquidation history
    Liquidations {
        /// Filter by market symbol
        #[arg(long)]
        symbol: Option<String>,
        /// Filter by subaccount index
        #[arg(long)]
        subaccount: Option<u8>,
        /// Max results to return (max 100)
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
    },

    /// Funding payment history
    Funding {
        /// Filter by market symbol
        #[arg(long)]
        symbol: Option<String>,
        /// Max results to return
        #[arg(long, default_value = "20")]
        limit: i64,
        /// Pagination cursor
        #[arg(long)]
        cursor: Option<String>,
    },

    /// PnL over time
    Pnl {
        /// Resolution: hourly or daily
        #[arg(long, default_value = "hourly")]
        resolution: String,
        /// Max results to return
        #[arg(long, default_value = "24")]
        limit: i64,
    },
}
