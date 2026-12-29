//! A value that is looked up again after a while.

use std::future::Future;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

/// Holds one value for `ttl`. Concurrent callers share one lookup; errors are
/// not kept.
#[derive(Debug)]
pub struct Cached<T> {
    ttl: Duration,
    slot: Mutex<Option<(T, Instant)>>,
}

impl<T: Clone> Cached<T> {
    /// An empty cache.
    pub fn new(ttl: Duration) -> Self {
        Self { ttl, slot: Mutex::new(None) }
    }

    /// The kept value, else what `load` returns.
    pub async fn get<E, F: Future<Output = Result<T, E>>>(&self, load: impl FnOnce() -> F) -> Result<T, E> {
        let mut slot = self.slot.lock().await;
        if let Some((value, until)) = slot.as_ref() {
            if Instant::now() < *until {
                return Ok(value.clone());
            }
        }
        let value = load().await?;
        *slot = Some((value.clone(), Instant::now() + self.ttl));
        Ok(value)
    }

    /// Forget the value.
    pub async fn clear(&self) {
        *self.slot.lock().await = None;
    }
}
