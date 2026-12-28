//! "Has anybody done this within the last while?" on the key-value store.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::KeyValueStore;
use carrier_core::{json, Result};

use super::json::text;

/// Expiring claims of one integration. Whoever could not finish the work gives
/// the claim back, so the next delivery can try again.
#[derive(Clone)]
pub struct Claims {
    store: Arc<dyn KeyValueStore>,
    namespace: &'static str,
}

impl Claims {
    /// Claims under `namespace`, which no other user of the store may share.
    pub fn new(store: Arc<dyn KeyValueStore>, namespace: &'static str) -> Self {
        Self { store, namespace }
    }

    /// `true` when nobody holds `key`; the caller holds it for `window` then.
    pub async fn claim(&self, key: &str, window: Duration) -> Result<bool> {
        self.store.set_once(self.namespace, key, json!({}), Some(window)).await
    }

    pub async fn is_held(&self, key: &str) -> Result<bool> {
        Ok(self.store.get(self.namespace, key).await?.is_some())
    }

    /// Keep `note` under `key` for `window`.
    pub async fn note(&self, key: &str, note: &str, window: Duration) -> Result<()> {
        self.store.set(self.namespace, key, json!({ "note": note }), Some(window)).await
    }

    pub async fn noted(&self, key: &str) -> Result<Option<String>> {
        Ok(self.store.get(self.namespace, key).await?.map(|value| text(&value["note"])))
    }

    /// Give `key` back.
    pub async fn release(&self, key: &str) -> Result<()> {
        self.store.delete(self.namespace, key).await.map(drop)
    }
}
