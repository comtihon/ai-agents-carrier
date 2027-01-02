use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::LeaseStore;
use carrier_core::Result;
use chrono::Utc;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const TTL: Duration = Duration::from_secs(30);
const RENEW_EVERY: Duration = Duration::from_secs(10);

pub(crate) fn key(session: &str) -> String {
    format!("chat:{session}")
}

/// The right to follow one session. Renewed in the background, because the
/// holder can be busy for minutes with starting an agent.
pub(crate) struct Lease {
    leases: Arc<dyn LeaseStore>,
    key: String,
    holder: String,
    ended: watch::Receiver<bool>,
    renewal: JoinHandle<()>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.renewal.abort();
    }
}

impl Lease {
    /// `None` when another process has it.
    pub async fn take(leases: &Arc<dyn LeaseStore>, session: &str, holder: &str) -> Result<Option<Self>> {
        let key = key(session);
        if !leases.acquire(&key, holder, 1, TTL, Utc::now()).await? {
            // Nobody waits in a queue here: whoever needs it looks again.
            leases.release(&key, holder).await?;
            return Ok(None);
        }
        let (end, ended) = watch::channel(false);
        let renewal = tokio::spawn(renew(Arc::clone(leases), key.clone(), holder.to_owned(), end));
        Ok(Some(Self { leases: Arc::clone(leases), key, holder: holder.to_owned(), ended, renewal }))
    }

    /// Waits until the lease is lost.
    pub fn lost(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut ended = self.ended.clone();
        async move {
            // An error means that the renewal is gone, and with it the lease.
            let _ = ended.wait_for(|ended| *ended).await;
        }
    }

    /// Ask the store, before something that only the holder may do.
    pub async fn is_held(&self) -> bool {
        self.leases.renew(&self.key, &self.holder, TTL).await.unwrap_or(false)
    }

    pub async fn release(self) {
        self.renewal.abort();
        if let Err(error) = self.leases.release(&self.key, &self.holder).await {
            tracing::warn!(key = self.key, %error, "could not release a chat session; it expires");
        }
    }
}

async fn renew(leases: Arc<dyn LeaseStore>, key: String, holder: String, end: watch::Sender<bool>) {
    let mut held = Instant::now();
    loop {
        tokio::time::sleep(RENEW_EVERY).await;
        match leases.renew(&key, &holder, TTL).await {
            Ok(true) => held = Instant::now(),
            Ok(false) => break,
            Err(error) => {
                tracing::warn!(key, %error, "could not renew a chat session");
                if held.elapsed() + RENEW_EVERY >= TTL {
                    break;
                }
            }
        }
    }
    end.send_replace(true);
}
