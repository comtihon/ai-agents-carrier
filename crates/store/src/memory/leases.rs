use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{Lease, LeaseInfo, LeaseStore};
use carrier_core::{Object, Result};
use chrono::{DateTime, Utc};

use super::{lock, Shared};
use crate::lease_queue::{self, encode_details, LeaseQueue, Request};

/// Leases of one process.
#[derive(Clone, Default)]
pub struct MemoryLeaseStore {
    keys: Shared<HashMap<String, LeaseQueue>>,
}

impl MemoryLeaseStore {
    /// The live entries of `key`.
    fn live(&self, key: &str) -> LeaseQueue {
        let mut queue = lock(&self.keys).get(key).cloned().unwrap_or_default();
        queue.drop_expired(Utc::now());
        queue
    }
}

#[async_trait]
impl LeaseStore for MemoryLeaseStore {
    async fn acquire(&self, key: &str, holder: &str, slots: u32, ttl: Duration, since: DateTime<Utc>) -> Result<bool> {
        let mut keys = lock(&self.keys);
        let queue = keys.entry(key.to_owned()).or_default();
        Ok(queue.acquire(&Request { holder, slots, ttl, since }, Utc::now()))
    }

    async fn renew(&self, key: &str, holder: &str, ttl: Duration) -> Result<bool> {
        Ok(lock(&self.keys).get_mut(key).is_some_and(|queue| queue.renew(holder, ttl, Utc::now())))
    }

    async fn release(&self, key: &str, holder: &str) -> Result<()> {
        let mut keys = lock(&self.keys);
        if let Some(queue) = keys.get_mut(key) {
            queue.release(holder);
        }
        keys.retain(|_, queue| !queue.is_empty());
        Ok(())
    }

    async fn inspect(&self, key: &str) -> Result<(Vec<Lease>, Vec<Lease>)> {
        Ok(self.live(key).leases(key))
    }

    async fn acquire_over(&self, key: &str, holder: &str, ttl: Duration) -> Result<()> {
        lock(&self.keys).entry(key.to_owned()).or_default().acquire_over(holder, ttl, Utc::now());
        Ok(())
    }

    async fn annotate(&self, key: &str, holder: &str, details: Object) -> Result<()> {
        let details = encode_details(details)?;
        let annotated = lock(&self.keys).get_mut(key).is_some_and(|q| q.annotate(holder, &details, Utc::now()));
        annotated.then_some(()).ok_or_else(|| lease_queue::no_entry(key, holder))
    }

    async fn inspect_detailed(&self, key: &str) -> Result<(Vec<LeaseInfo>, Vec<LeaseInfo>)> {
        Ok(self.live(key).details(key))
    }

    async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let now = Utc::now();
        let mut keys = lock(&self.keys);
        keys.retain(|_, queue| {
            queue.drop_expired(now);
            !queue.is_empty()
        });
        let mut found: Vec<_> = keys.keys().filter(|key| key.starts_with(prefix)).cloned().collect();
        found.sort();
        Ok(found)
    }
}
