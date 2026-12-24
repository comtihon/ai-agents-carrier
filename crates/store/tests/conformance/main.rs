//! Every guarantee of the storage ports, checked against each implementation.
//!
//! MongoDB is tested when `CARRIER_TEST_MONGO_URI` names a server; set
//! `CARRIER_REQUIRE_MONGO=1` to fail instead of skipping when it does not.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod blobs;
mod checkpoints;
mod key_values;
mod leases;
mod mongo_format;
mod repositories;
mod run_changes;
mod run_operations;
mod runs;

use std::future::Future;
use std::panic::{resume_unwind, AssertUnwindSafe};

use carrier_store::Store;
use futures::future::{join_all, BoxFuture};
use futures::FutureExt;

/// Run `test` on an empty database of its own, dropped afterwards.
async fn on_mongo<F: Future<Output = ()>>(test: impl FnOnce(Store) -> F) {
    on_database(|store, _| test(store)).await;
}

/// Like [`on_mongo`], with direct access to the same database.
async fn on_database<F: Future<Output = ()>>(test: impl FnOnce(Store, mongodb::Database) -> F) {
    let Ok(uri) = std::env::var("CARRIER_TEST_MONGO_URI") else {
        assert!(
            std::env::var("CARRIER_REQUIRE_MONGO").as_deref() != Ok("1"),
            "CARRIER_REQUIRE_MONGO is set but CARRIER_TEST_MONGO_URI is not"
        );
        eprintln!("skipped: CARRIER_TEST_MONGO_URI is not set");
        return;
    };
    let name = format!("carrier_test_{}", uuid::Uuid::new_v4().simple());
    let store = Store::mongo(&uri, &name).await.unwrap();
    let database = mongodb::Client::with_uri_str(&uri).await.unwrap().database(&name);
    let test = async {
        store.ensure_indexes().await.unwrap();
        test(store, database.clone()).await;
    };
    let result = AssertUnwindSafe(test).catch_unwind().await;
    database.drop().await.unwrap();
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

/// Run each function once per database.
macro_rules! conformance {
    ($($name:ident),* $(,)?) => {
        mod memory {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                super::$name(carrier_store::Store::memory()).await;
            })*
        }
        mod mongo {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                crate::on_mongo(super::$name).await;
            })*
        }
    };
}
pub(crate) use conformance;

/// Start `count` tasks at once and collect their results.
async fn at_once<T: Send + 'static>(count: usize, task: impl Fn(usize) -> BoxFuture<'static, T>) -> Vec<T> {
    let tasks: Vec<_> = (0..count).map(|i| tokio::spawn(task(i))).collect();
    join_all(tasks).await.into_iter().map(|result| result.unwrap()).collect()
}
