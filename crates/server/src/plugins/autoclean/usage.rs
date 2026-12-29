//! When scripts and agents were last used.

use std::collections::BTreeMap;

use async_trait::async_trait;
use carrier_core::Result;
use carrier_usage::{Ledger, UsedKind};
use chrono::{DateTime, Utc};

use super::records::Kind;

/// Whoever records the use of things. An error ends a pass before it deletes
/// anything.
#[async_trait]
pub trait LastUse: Send + Sync {
    /// By id. One that is missing is unknown, which is not "unused".
    async fn last_used(&self, kind: Kind) -> Result<BTreeMap<String, DateTime<Utc>>>;
    /// Since when every use is recorded; `None`: nothing is.
    async fn recorded_since(&self) -> Result<Option<DateTime<Utc>>>;
}

#[async_trait]
impl LastUse for Ledger {
    async fn last_used(&self, kind: Kind) -> Result<BTreeMap<String, DateTime<Utc>>> {
        match kind {
            Kind::Script => Self::last_used(self, UsedKind::Script).await,
            Kind::Agent => Self::last_used(self, UsedKind::Agent).await,
            Kind::Run => Ok(BTreeMap::new()),
        }
    }

    async fn recorded_since(&self) -> Result<Option<DateTime<Utc>>> {
        Self::recorded_since(self).await
    }
}
