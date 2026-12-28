//! Keeps what the agent says about its quota with its machine.

use std::time::Duration;

use tokio::sync::watch;

use crate::acp::site::Site;
use crate::limits::meters::QuotaMeter;

/// A turn can take hours, and an adapter reports after every few requests.
const STORE_EVERY: Duration = Duration::from_secs(60);

/// `None` until the agent said something.
pub(super) type Heard = Option<Vec<QuotaMeter>>;

pub(super) struct Keeper {
    heard: watch::Receiver<Heard>,
    stored: Heard,
}

impl Keeper {
    pub fn new(heard: watch::Receiver<Heard>) -> Self {
        Self { heard, stored: None }
    }

    /// Store changes during a turn; never ends. May be dropped at any point:
    /// [`Self::catch_up`] does the rest.
    pub async fn follow(&mut self, site: &dyn Site) {
        while self.heard.changed().await.is_ok() {
            self.catch_up(site).await;
            tokio::time::sleep(STORE_EVERY).await;
        }
        std::future::pending().await
    }

    pub async fn catch_up(&mut self, site: &dyn Site) {
        let heard = self.heard.borrow_and_update().clone();
        if let Some(meters) = heard.clone().filter(|_| heard != self.stored) {
            site.set_quota(meters).await;
            self.stored = heard;
        }
    }
}
