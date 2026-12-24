//! The storage ports in memory, for tests and development without a database.
//!
//! Definitions and runs go through the same document conversion as with
//! MongoDB, so whatever would not survive a round trip there (precision below
//! a millisecond, integers that are too large) does not survive here either.

mod blob;
mod key_value;
mod leases;
mod repository;
mod runs;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use carrier_core::model::Document as Model;
use carrier_graph::MemoryCheckpointer;
use mongodb::bson::Document;

use crate::key_value::Space;

pub use blob::MemoryBlobStore;
pub use key_value::MemoryKeyValueStore;
pub use leases::MemoryLeaseStore;
pub use repository::MemoryRepository;
pub use runs::MemoryRunStore;

type Shared<T> = Arc<Mutex<T>>;
type Documents = BTreeMap<String, Document>;

/// Data stays consistent across a panic elsewhere: every critical section
/// writes once, at its end.
fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Everything handed out by one store, and by its clones, shares its data.
#[derive(Clone, Default)]
pub struct MemoryStore {
    collections: Shared<HashMap<&'static str, Shared<Documents>>>,
    runs: MemoryRunStore,
    leases: MemoryLeaseStore,
    key_values: MemoryKeyValueStore,
    workflow_storage: MemoryKeyValueStore,
    checkpointer: Arc<MemoryCheckpointer>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self { workflow_storage: MemoryKeyValueStore::new(Space::WorkflowStorage), ..Self::default() }
    }

    /// See [`crate::MongoStore::with_unowned_grace`].
    pub fn with_unowned_grace(self, grace: Duration) -> Self {
        Self { runs: self.runs.with_unowned_grace(grace), ..self }
    }

    pub fn repository<T: Model>(&self) -> MemoryRepository<T> {
        MemoryRepository::new(Arc::clone(lock(&self.collections).entry(T::COLLECTION).or_default()))
    }

    pub fn runs(&self) -> MemoryRunStore {
        self.runs.clone()
    }

    pub fn leases(&self) -> MemoryLeaseStore {
        self.leases.clone()
    }

    /// Carrier's own small values.
    pub fn key_values(&self) -> MemoryKeyValueStore {
        self.key_values.clone()
    }

    /// What `storage` steps keep; the namespace is the workflow id.
    pub fn workflow_storage(&self) -> MemoryKeyValueStore {
        self.workflow_storage.clone()
    }

    pub fn checkpointer(&self) -> Arc<MemoryCheckpointer> {
        Arc::clone(&self.checkpointer)
    }
}
