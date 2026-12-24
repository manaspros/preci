//! Meters model calls and stops them at a budget.
//!
//! The laptop runs [`Meter`] between an eval tool and the provider. The org server uses the same
//! [`classify`], [`Ledger`], [`UsageReader`] and [`send`] for its model proxy.
//!
//! A call whose usage can't be read is counted as its estimate, never as zero.

mod answers;
mod forward;
mod ledger;
mod serve;
mod usage;

pub use answers::Unanswered;
pub use forward::{
    ForwardError, ForwardReply, ForwardRequest, Upstream, check_public, send, send_public,
};
pub use ledger::{Ledger, Refused, Spent, Ticket};
pub use serve::{MAX_BODY, Meter};
pub use usage::{
    CallFacts, HideUsage, Provider, Receipt, Usage, UsageReader, ask_for_usage, classify,
};
