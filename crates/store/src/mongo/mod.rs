//! The storage ports on MongoDB.

mod checkpoints;
mod error;
mod key_value;
mod leases;
mod repository;
mod row;
mod runs;
mod state_values;

use std::time::Duration;

use carrier_core::model::Document as Model;
use carrier_core::Result;
use mongodb::bson::{doc, Document};
use mongodb::options::{ClientOptions, IndexOptions};
use mongodb::{Client, Collection, Database, IndexModel};

use crate::indexes::INDEXES;
use crate::key_value::Space;
use crate::run_document::UNOWNED_GRACE;

pub use checkpoints::MongoCheckpointer;
pub use key_value::MongoKeyValueStore;
pub use leases::MongoLeaseStore;
pub use repository::MongoRepository;
pub use runs::MongoRunStore;

use error::fault;
use row::Row;

/// One client (a connection pool) and one database for everything carrier
/// stores. Cheap to clone; everything handed out shares the pool.
#[derive(Debug, Clone)]
pub struct MongoStore {
    database: Database,
    unowned_grace: Duration,
}

impl MongoStore {
    /// Fails on a malformed URI. The server is contacted with the first
    /// operation, see [`Self::ping`].
    pub async fn connect(uri: &str, database: &str) -> Result<Self> {
        let mut options = ClientOptions::parse(uri).await.map_err(fault("MONGODB_URI"))?;
        options.app_name.get_or_insert_with(|| "carrier".to_owned());
        let client = Client::with_options(options).map_err(fault("MONGODB_URI"))?;
        Ok(Self { database: client.database(database), unowned_grace: UNOWNED_GRACE })
    }

    /// How long a running run that nobody owns may go unwritten before
    /// `RunStore::abandoned` lists it (`RUN_UNOWNED_GRACE_S`); 60 s by default.
    pub fn with_unowned_grace(self, unowned_grace: Duration) -> Self {
        Self { unowned_grace, ..self }
    }

    /// Whether the server answers, for readiness checks.
    pub async fn ping(&self) -> Result<()> {
        self.database.run_command(doc! {"ping": 1}).await.map_err(fault("ping"))?;
        Ok(())
    }

    /// Create missing indexes. Call at startup, before the first run: the
    /// unique ones are what keeps a redelivered trigger from starting twice.
    pub async fn ensure_indexes(&self) -> Result<()> {
        for index in INDEXES {
            let keys = index.keys.iter().map(|(k, direction)| ((*k).to_owned(), (*direction).into()));
            let filter = index.only_strings.map(|field| doc! {field: {"$type": "string"}});
            let mut options = IndexOptions::default();
            options.name = Some(index.name());
            options.unique = index.unique.then_some(true);
            options.sparse = index.sparse.then_some(true);
            options.partial_filter_expression = filter;
            options.expire_after = index.expire_after;
            let model = IndexModel::builder().keys(keys.collect::<Document>()).options(options).build();
            let what = format!("index '{}' of '{}'", index.name(), index.collection);
            self.collection(index.collection).create_index(model).await.map_err(fault(&what))?;
        }
        Ok(())
    }

    pub fn repository<T: Model>(&self) -> MongoRepository<T> {
        MongoRepository::new(self.collection(T::COLLECTION))
    }

    pub fn runs(&self) -> MongoRunStore {
        MongoRunStore::new(self)
    }

    pub fn leases(&self) -> MongoLeaseStore {
        MongoLeaseStore::new(self)
    }

    /// Carrier's own small values.
    pub fn key_values(&self) -> MongoKeyValueStore {
        MongoKeyValueStore::new(self, Space::Internal)
    }

    /// What `storage` steps keep; the namespace is the workflow id.
    pub fn workflow_storage(&self) -> MongoKeyValueStore {
        MongoKeyValueStore::new(self, Space::WorkflowStorage)
    }

    pub fn checkpointer(&self) -> MongoCheckpointer {
        MongoCheckpointer::new(self)
    }

    fn collection(&self, name: &str) -> Collection<Row> {
        self.database.collection(name)
    }
}
