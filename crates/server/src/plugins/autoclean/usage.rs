//! When scripts and agents were last used.

use std::collections::BTreeMap;

use async_trait::async_trait;
use carrier_core::Result;
use chrono::{DateTime, Utc};

use super::records::Kind;

/// Whoever records the use of things.
#[async_trait]
pub trait LastUse: Send + Sync {
    /// By id. One that is missing is unknown, which is not "unused": records
    /// only reach back to when they were begun.
    async fn last_used(&self, kind: Kind) -> Result<BTreeMap<String, DateTime<Utc>>>;
    /// Whether anything is recorded at all.
    async fn is_recorded(&self) -> Result<bool>;
}

/// Nobody records it.
pub struct Unrecorded;

#[async_trait]
impl LastUse for Unrecorded {
    async fn last_used(&self, _: Kind) -> Result<BTreeMap<String, DateTime<Utc>>> {
        Ok(BTreeMap::new())
    }

    async fn is_recorded(&self) -> Result<bool> {
        Ok(false)
    }
}
