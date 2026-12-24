use std::future::Future;
use std::panic::{resume_unwind, AssertUnwindSafe};

use carrier_store::Store;
use futures::FutureExt;

/// A database processes can be started on, one after the other.
#[derive(Clone)]
pub enum Database {
    Memory(Store),
    Mongo { uri: String, name: String },
}

impl Database {
    /// What one process holds: with MongoDB, connections of its own.
    pub async fn open(&self) -> Store {
        match self {
            Self::Memory(store) => store.clone(),
            Self::Mongo { uri, name } => Store::mongo(uri, name).await.unwrap(),
        }
    }
}

/// Run `test` on an empty database of its own, dropped afterwards.
pub async fn on_mongo<F: Future<Output = ()>>(test: impl FnOnce(Database) -> F) {
    let Ok(uri) = std::env::var("CARRIER_TEST_MONGO_URI") else {
        let required = std::env::var("CARRIER_REQUIRE_MONGO").as_deref() == Ok("1");
        assert!(!required, "CARRIER_REQUIRE_MONGO is set but CARRIER_TEST_MONGO_URI is not");
        eprintln!("skipped: CARRIER_TEST_MONGO_URI is not set");
        return;
    };
    let name = format!("carrier_test_{}", uuid::Uuid::new_v4().simple());
    let database = Database::Mongo { uri: uri.clone(), name: name.clone() };
    database.open().await.ensure_indexes().await.unwrap();
    let result = AssertUnwindSafe(test(database)).catch_unwind().await;
    mongodb::Client::with_uri_str(&uri).await.unwrap().database(&name).drop().await.unwrap();
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

/// Run each function once per database.
macro_rules! on_each_database {
    ($($name:ident),* $(,)?) => {
        mod memory {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                super::$name(crate::database::Database::Memory(carrier_store::Store::memory())).await;
            })*
        }
        mod mongo {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                crate::database::on_mongo(super::$name).await;
            })*
        }
    };
}
pub(crate) use on_each_database;
