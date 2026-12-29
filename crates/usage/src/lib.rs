//! What was used: tokens, runs, traffic, events, scripts.
//!
//! Everything that uses something reports it to the [`Ledger`] through
//! [`carrier_core::ports::UsageLog`]. The ledger adds it to counters per hour
//! and per day, apart from the runs, so that deleting runs does not shrink any
//! statistics, and remembers when agents, scripts and workflows were last used.
//! [`Statistics`] reads the counters for a caller and shows only what belongs
//! to something they may see.

mod bucket;
mod ledger;
mod period;
mod report;
mod runs;
mod scene;
mod sweep;

pub use bucket::{UsageBucket, UsageMark, UsedKind};
pub use ledger::{day_start, month_start, Ledger, Spender, SpentOn, Tokens};
pub use period::{Period, Window};
pub use report::{ActiveAgent, EventFacts, ScriptFacts, SourceFacts, Statistics};
pub use runs::RunUsage;
pub use scene::Question;
pub use sweep::UsageSweep;
