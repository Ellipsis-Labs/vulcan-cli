//! Account subcommand definitions.

use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum AccountCommand {
    /// Register a trader account on Phoenix
    Register {
        /// Referral code. When omitted, registers through Phoenix builder
        /// onboarding, which needs no referral code.
        #[arg(long)]
        referral_code: Option<String>,

        /// Max positions for the cross-margin trader account (32-128, default 128)
        #[arg(long)]
        max_positions: Option<u32>,

        /// Trader authority to register (default: the active wallet). May be an
        /// off-curve address such as a PDA; the active wallet pays fees and
        /// rent. Not supported with --referral-code.
        #[arg(long, value_name = "PUBKEY")]
        trader_authority: Option<String>,
    },

    /// Show trader account details (PDA, subaccounts, margin mode)
    Info,

    /// List all subaccounts
    Subaccounts,

    /// Create a new subaccount
    CreateSubaccount {
        /// PDA index
        #[arg(long, default_value = "0")]
        pda_index: u8,

        /// Subaccount index
        #[arg(long)]
        subaccount_index: u8,
    },
}
