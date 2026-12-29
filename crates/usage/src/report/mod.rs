//! The statistics, one file per screen.

mod agents;
mod datasources;
mod events;
mod runs;
mod runtimes;
mod scripts;
mod teams;

use std::sync::Arc;

use carrier_auth::access::Catalog;
use carrier_auth::directory::Directory;

use crate::Ledger;

pub use agents::ActiveAgent;
pub use datasources::SourceFacts;
pub use events::EventFacts;
pub use scripts::ScriptFacts;

/// Answers questions about usage, each for a caller.
#[derive(Clone)]
pub struct Statistics {
    ledger: Arc<Ledger>,
    catalog: Arc<Catalog>,
    directory: Arc<Directory>,
}

impl Statistics {
    /// `catalog` must include every kind that is reported on.
    pub fn new(ledger: Arc<Ledger>, catalog: Arc<Catalog>, directory: Arc<Directory>) -> Self {
        Self { ledger, catalog, directory }
    }
}
