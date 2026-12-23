//! Values for steps of a run this process does not execute.
//!
//! An agent's callback or a decision may reach any replica. When the run is
//! executing elsewhere the value waits here; the executor looks on every
//! heartbeat and whenever the run pauses.

use std::sync::Arc;

use carrier_core::ports::KeyValueStore;
use carrier_core::{Result, Value};

#[derive(Clone)]
pub(super) struct Mailbox {
    store: Arc<dyn KeyValueStore>,
}

fn namespace(run_id: &str) -> String {
    format!("run_mail:{run_id}")
}

impl Mailbox {
    pub(super) fn new(store: Arc<dyn KeyValueStore>) -> Self {
        Self { store }
    }

    /// False when a value for this step is already waiting.
    pub(super) async fn post(&self, run_id: &str, step_id: &str, value: Value) -> Result<bool> {
        self.store.set_once(&namespace(run_id), step_id, value, None).await
    }

    pub(super) async fn all(&self, run_id: &str) -> Result<Vec<(String, Value)>> {
        let mut mail = Vec::new();
        for step_id in self.store.keys(&namespace(run_id)).await? {
            if let Some(value) = self.store.get(&namespace(run_id), &step_id).await? {
                mail.push((step_id, value));
            }
        }
        Ok(mail)
    }

    /// The value was committed, or nobody will take it.
    pub(super) async fn remove(&self, run_id: &str, step_id: &str) -> Result<()> {
        self.store.delete(&namespace(run_id), step_id).await.map(drop)
    }

    pub(super) async fn clear(&self, run_id: &str) -> Result<()> {
        for step_id in self.store.keys(&namespace(run_id)).await? {
            self.remove(run_id, &step_id).await?;
        }
        Ok(())
    }
}
