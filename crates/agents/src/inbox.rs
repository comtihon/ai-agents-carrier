//! Messages for agents that are working right now.
//!
//! An agent that keeps a session between turns takes them as its next turn;
//! an urgent one ends the current turn early. The sender and the agent's step
//! must run in the same process. What nobody took is dropped with the run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

#[derive(Default)]
struct Letters {
    texts: Vec<String>,
    urgent: bool,
    arrived: Arc<Notify>,
}

/// One per process; clones share the messages.
#[derive(Clone, Default)]
pub struct Inbox {
    runs: Arc<Mutex<HashMap<String, Letters>>>,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Letters>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `urgent`: interrupt the turn in progress.
    pub fn send(&self, run_id: &str, text: &str, urgent: bool) {
        let mut runs = self.lock();
        let letters = runs.entry(run_id.to_owned()).or_default();
        letters.texts.push(text.to_owned());
        letters.urgent |= urgent;
        if urgent {
            letters.arrived.notify_waiters();
        }
    }

    /// Everything not taken yet, oldest first.
    pub fn take(&self, run_id: &str) -> Vec<String> {
        let mut runs = self.lock();
        let Some(letters) = runs.get_mut(run_id) else { return Vec::new() };
        letters.urgent = false;
        std::mem::take(&mut letters.texts)
    }

    pub fn forget(&self, run_id: &str) {
        self.lock().remove(run_id);
    }

    /// Returns once an urgent message waits.
    pub async fn urgent(&self, run_id: &str) {
        loop {
            let arrived = {
                let mut runs = self.lock();
                let letters = runs.entry(run_id.to_owned()).or_default();
                if letters.urgent {
                    return;
                }
                Arc::clone(&letters.arrived).notified_owned()
            };
            arrived.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_urgent_messages_interrupt() {
        let inbox = Inbox::default();
        let waiting = tokio::spawn({
            let inbox = inbox.clone();
            async move { inbox.urgent("r").await }
        });
        tokio::task::yield_now().await;
        inbox.send("r", "fyi", false);
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        inbox.send("r", "stop", true);
        waiting.await.unwrap();
        assert_eq!(inbox.take("r"), ["fyi", "stop"]);
        assert!(inbox.take("r").is_empty());
    }
}
