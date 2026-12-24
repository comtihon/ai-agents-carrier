//! MongoDB, in-memory and blob implementations of the storage ports.
//!
//! [`Store`] is the entry point: it opens one database, or none, and hands out
//! the ports. Blobs are independent of it, see [`blob`]; so is
//! [`WorkflowFiles`], which replaces the workflow repository in deployments
//! that keep definitions as files.
//!
//! Collections, field names, BSON types and indexes are shared with other
//! carrier versions working on the same database.

pub mod blob;
mod codec;
mod indexes;
mod key_value;
mod lease_queue;
pub mod memory;
pub mod mongo;
mod query;
mod run_changes;
mod run_document;
mod workflow_files;

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::Document;
use carrier_core::ports::{KeyValueStore, LeaseStore, Repository, RunStore};
use carrier_core::{Error, Result};
use carrier_graph::Checkpointer;

pub use memory::MemoryStore;
pub use mongo::MongoStore;
pub use workflow_files::WorkflowFiles;

/// The database of this deployment.
#[derive(Clone)]
pub enum Store {
    Mongo(MongoStore),
    /// Everything is lost with the process, and nothing is shared with other
    /// replicas.
    Memory(MemoryStore),
}

macro_rules! ports {
    ($($(#[$doc:meta])* $name:ident: $port:ident),* $(,)?) => {$(
        $(#[$doc])*
        pub fn $name(&self) -> Arc<dyn $port> {
            match self {
                Self::Mongo(store) => Arc::new(store.$name()),
                Self::Memory(store) => Arc::new(store.$name()),
            }
        }
    )*};
}

impl Store {
    pub async fn mongo(uri: &str, database: &str) -> Result<Self> {
        MongoStore::connect(uri, database).await.map(Self::Mongo)
    }

    pub fn memory() -> Self {
        Self::Memory(MemoryStore::new())
    }

    /// How long a running run that nobody owns may go unwritten before
    /// `RunStore::abandoned` lists it (`RUN_UNOWNED_GRACE_S`); 60 s by default.
    pub fn with_unowned_grace(self, grace: Duration) -> Self {
        match self {
            Self::Mongo(store) => Self::Mongo(store.with_unowned_grace(grace)),
            Self::Memory(store) => Self::Memory(store.with_unowned_grace(grace)),
        }
    }

    /// Call once at startup, before anything is stored.
    pub async fn ensure_indexes(&self) -> Result<()> {
        match self {
            Self::Mongo(store) => store.ensure_indexes().await,
            Self::Memory(_) => Ok(()),
        }
    }

    /// Whether the database answers.
    pub async fn ping(&self) -> Result<()> {
        match self {
            Self::Mongo(store) => store.ping().await,
            Self::Memory(_) => Ok(()),
        }
    }

    pub fn repository<T: Document>(&self) -> Arc<dyn Repository<T>> {
        match self {
            Self::Mongo(store) => Arc::new(store.repository::<T>()),
            Self::Memory(store) => Arc::new(store.repository::<T>()),
        }
    }

    ports! {
        runs: RunStore,
        leases: LeaseStore,
        /// Carrier's own settings, claims and single-use tokens.
        key_values: KeyValueStore,
        /// What `storage` steps keep. The namespace is the workflow id; these
        /// entries and those of [`Self::key_values`] never mix.
        workflow_storage: KeyValueStore,
    }

    pub fn checkpointer(&self) -> Arc<dyn Checkpointer> {
        match self {
            Self::Mongo(store) => Arc::new(store.checkpointer()),
            Self::Memory(store) => store.checkpointer(),
        }
    }
}

fn already_exists<T: Document>(item: &T) -> Error {
    Error::Conflict(format!("{} '{}' already exists", T::KIND, item.id()))
}

fn not_unique<T: Document>(item: &T) -> Error {
    let fields: Vec<_> = indexes::unique_fields(T::COLLECTION).collect();
    Error::Conflict(format!("{} '{}': another one has the same {}", T::KIND, item.id(), fields.join(", ")))
}
