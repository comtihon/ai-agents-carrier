use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;

use crate::{Checkpoint, Checkpointer, State, StoreError};

#[derive(Default)]
struct Inner {
    checkpoints: HashMap<String, Checkpoint>,
    entries: HashMap<(String, String), State>,
}

/// Checkpoints in memory: for tests and throw-away runs.
#[derive(Default)]
pub struct MemoryCheckpointer {
    inner: Mutex<Inner>,
}

impl MemoryCheckpointer {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Checkpointer for MemoryCheckpointer {
    async fn load(&self, run_id: &str) -> Result<Option<Checkpoint>, StoreError> {
        Ok(self.lock().checkpoints.get(run_id).cloned())
    }

    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), StoreError> {
        let mut inner = self.lock();
        let stored = inner.checkpoints.get(&checkpoint.run_id).map_or(0, |c| c.seq);
        if stored + 1 != checkpoint.seq {
            return Err(StoreError::Stale { run_id: checkpoint.run_id.clone(), seq: stored });
        }
        inner.checkpoints.insert(checkpoint.run_id.clone(), checkpoint.clone());
        Ok(())
    }

    async fn save_entry(&self, run_id: &str, node: &str, state: &State) -> Result<(), StoreError> {
        self.lock().entries.insert((run_id.to_owned(), node.to_owned()), state.clone());
        Ok(())
    }

    async fn load_entry(&self, run_id: &str, node: &str) -> Result<Option<State>, StoreError> {
        Ok(self.lock().entries.get(&(run_id.to_owned(), node.to_owned())).cloned())
    }

    async fn delete(&self, run_id: &str) -> Result<(), StoreError> {
        let mut inner = self.lock();
        inner.checkpoints.remove(run_id);
        inner.entries.retain(|(run, _), _| run != run_id);
        Ok(())
    }
}
