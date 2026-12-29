use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use carrier_core::Result;
use tokio::time::Instant;

type Slot = Arc<tokio::sync::Mutex<Option<(String, Instant)>>>;

/// Keeps short-lived access tokens until shortly before they expire.
///
/// Concurrent callers of one key wait for a single request; callers of other
/// keys are not held up. Every token is made known to the secret masker.
#[derive(Debug)]
pub struct TokenCache<K> {
    refresh_before: Duration,
    slots: Mutex<HashMap<K, Slot>>,
}

impl<K: Eq + Hash + Debug> TokenCache<K> {
    /// `refresh_before`: how long before its expiry a token is replaced.
    pub fn new(refresh_before: Duration) -> Self {
        Self { refresh_before, slots: Mutex::default() }
    }

    /// The cached token of `key`, else what `mint` returns: the token and how
    /// long it is valid.
    pub async fn get<F, Fut>(&self, key: K, mint: F) -> Result<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<(String, Duration)>>,
    {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(slots.entry(key).or_default())
        };
        let mut slot = slot.lock().await;
        if let Some((token, refresh_at)) = slot.as_ref() {
            if Instant::now() < *refresh_at {
                return Ok(token.clone());
            }
        }
        let (token, lifetime) = mint().await?;
        crate::mask::masker().add(&token);
        *slot = Some((token.clone(), Instant::now() + lifetime.saturating_sub(self.refresh_before)));
        Ok(token)
    }

    /// Forget the token of `key`, for one an upstream refused.
    pub fn invalidate(&self, key: &K) {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use carrier_core::Error;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn refreshes_shortly_before_expiry() {
        let cache = TokenCache::new(Duration::from_secs(60));
        let minted = AtomicU32::new(0);
        let get = || {
            cache.get("a", || async {
                let n = minted.fetch_add(1, Ordering::SeqCst);
                Ok((format!("token-{n}"), Duration::from_secs(100)))
            })
        };
        assert_eq!(get().await.unwrap(), "token-0");
        tokio::time::advance(Duration::from_secs(39)).await;
        assert_eq!(get().await.unwrap(), "token-0");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(get().await.unwrap(), "token-1");
        cache.invalidate(&"a");
        assert_eq!(get().await.unwrap(), "token-2");
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_request_and_failures_are_not_kept() {
        let cache = TokenCache::new(Duration::ZERO);
        let minted = AtomicU32::new(0);
        let get = || {
            cache.get(1, || async {
                tokio::task::yield_now().await;
                minted.fetch_add(1, Ordering::SeqCst);
                Ok(("t".to_owned(), Duration::from_secs(100)))
            })
        };
        let (a, b, c) = tokio::join!(get(), get(), get());
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        assert_eq!(minted.load(Ordering::SeqCst), 1);

        let failed = cache.get(2, || async { Err(Error::Unavailable("down".into())) }).await;
        assert!(failed.is_err());
        assert!(cache.get(2, || async { Ok(("x".into(), Duration::from_secs(1))) }).await.is_ok());
    }
}
