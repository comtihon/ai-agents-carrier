use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::KeyValueStore;
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, Utc};

use super::{lock, Shared};
use crate::codec::encode_value;
use crate::key_value::Space;
use crate::lease_queue::expiry;

struct Entry {
    value: Value,
    expires_at: Option<DateTime<Utc>>,
}

/// Small values by namespace and key.
#[derive(Clone)]
pub struct MemoryKeyValueStore {
    space: Space,
    entries: Shared<BTreeMap<(String, String), Entry>>,
}

impl Default for MemoryKeyValueStore {
    fn default() -> Self {
        Self::new(Space::Internal)
    }
}

impl MemoryKeyValueStore {
    pub(super) fn new(space: Space) -> Self {
        Self { space, entries: Shared::default() }
    }

    fn entry(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<Entry> {
        let value = self.space.admit(namespace, key, value)?;
        // Refuse here what the database could not hold.
        encode_value(&value).map_err(|e| Error::Invalid(format!("storage entry '{key}' of '{namespace}': {e}")))?;
        Ok(Entry { value, expires_at: ttl.map(|ttl| expiry(Utc::now(), ttl)) })
    }
}

fn is_live(entry: &Entry) -> bool {
    entry.expires_at.is_none_or(|at| at > Utc::now())
}

fn id(namespace: &str, key: &str) -> (String, String) {
    (namespace.to_owned(), key.to_owned())
}

#[async_trait]
impl KeyValueStore for MemoryKeyValueStore {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        let entries = lock(&self.entries);
        Ok(entries.get(&id(namespace, key)).filter(|e| is_live(e)).map(|e| e.value.clone()))
    }

    async fn set(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<()> {
        let entry = self.entry(namespace, key, value, ttl)?;
        lock(&self.entries).insert(id(namespace, key), entry);
        Ok(())
    }

    async fn set_once(&self, namespace: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<bool> {
        let entry = self.entry(namespace, key, value, ttl)?;
        let mut entries = lock(&self.entries);
        entries.retain(|_, e| is_live(e));
        if entries.contains_key(&id(namespace, key)) {
            return Ok(false);
        }
        entries.insert(id(namespace, key), entry);
        Ok(true)
    }

    async fn take(&self, namespace: &str, key: &str) -> Result<Option<Value>> {
        let taken = lock(&self.entries).remove(&id(namespace, key));
        Ok(taken.filter(is_live).map(|e| e.value))
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<bool> {
        Ok(self.take(namespace, key).await?.is_some())
    }

    async fn keys(&self, namespace: &str) -> Result<Vec<String>> {
        let entries = lock(&self.entries);
        let live = entries.iter().filter(|((ns, _), entry)| ns == namespace && is_live(entry));
        Ok(live.map(|((_, key), _)| key.clone()).collect())
    }
}
