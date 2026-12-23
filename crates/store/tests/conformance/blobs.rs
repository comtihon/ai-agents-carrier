use std::time::Duration;

use carrier_core::ports::{BlobStore, SignedMethod};
use carrier_core::{Error, Result};
use carrier_store::blob::DirectoryBlobStore;
use carrier_store::memory::MemoryBlobStore;
use chrono::{TimeDelta, Utc};
use futures::{stream, StreamExt, TryStreamExt};

/// The Google store has tests of its own, against a scripted server.
macro_rules! conformance {
    ($($name:ident),* $(,)?) => {
        mod memory {
            $(#[tokio::test]
            async fn $name() {
                super::$name(&super::MemoryBlobStore::default()).await;
            })*
        }
        mod directory {
            $(#[tokio::test]
            async fn $name() {
                let directory = tempfile::tempdir().unwrap();
                super::$name(&super::DirectoryBlobStore::new(directory.path().join("blobs"))).await;
            })*
        }
    };
}

conformance!(
    objects_are_written_and_read,
    a_failed_write_changes_nothing,
    prefixes_select_objects,
    old_objects_are_deleted,
    pinned_objects_are_kept,
    signed_urls_are_not_offered,
    keys_are_checked
);

async fn write(store: &dyn BlobStore, key: &str, chunks: &[&str]) -> Result<(String, u64)> {
    let chunks: Vec<_> = chunks.iter().map(|chunk| Ok(chunk.as_bytes().to_vec())).collect();
    store.write(key, stream::iter(chunks).boxed()).await
}

async fn read(store: &dyn BlobStore, key: &str) -> Result<String> {
    let bytes: Vec<u8> = store.read(key).await?.try_concat().await?;
    Ok(String::from_utf8(bytes).unwrap())
}

async fn keys(store: &dyn BlobStore, prefix: &str) -> Vec<String> {
    store.list(prefix).await.unwrap().into_iter().map(|(key, _)| key).collect()
}

async fn objects_are_written_and_read(store: &dyn BlobStore) {
    let (uri, size) = write(store, "runs/r/plan.md", &["ab", "", "cde"]).await.unwrap();
    assert!(uri.ends_with("/runs/r/plan.md") && uri.contains("://"), "{uri}");
    assert_eq!(size, 5);
    assert_eq!(read(store, "runs/r/plan.md").await.unwrap(), "abcde");
    write(store, "runs/r/plan.md", &["new"]).await.unwrap();
    assert_eq!(read(store, "runs/r/plan.md").await.unwrap(), "new");
    assert_eq!(write(store, "empty", &[]).await.unwrap().1, 0);
    assert_eq!(read(store, "empty").await.unwrap(), "");
    let long = "0123456789".repeat(100_000);
    write(store, "long", &[&long]).await.unwrap();
    assert_eq!(read(store, "long").await.unwrap(), long);
    assert!(matches!(read(store, "runs/r/none.md").await, Err(Error::NotFound(_))));
}

async fn a_failed_write_changes_nothing(store: &dyn BlobStore) {
    write(store, "a", &["old"]).await.unwrap();
    let broken = || stream::iter([Ok(b"half".to_vec()), Err(Error::Upstream("lost".into()))]).boxed();
    assert_eq!(store.write("a", broken()).await, Err(Error::Upstream("lost".into())));
    assert_eq!(store.write("b", broken()).await, Err(Error::Upstream("lost".into())));
    assert_eq!(read(store, "a").await.unwrap(), "old");
    assert_eq!(store.list("").await.unwrap(), [("a".to_owned(), 3)]);
}

async fn prefixes_select_objects(store: &dyn BlobStore) {
    assert!(store.list("").await.unwrap().is_empty());
    assert!(store.list("runs/r1/").await.unwrap().is_empty());
    for key in ["runs/r1/a.md", "runs/r1/deep/b.md", "runs/r10/a.md", "ds_1.jsonl", "ds_2.jsonl", "other"] {
        write(store, key, &["x"]).await.unwrap();
    }
    assert_eq!(keys(store, "runs/r1/").await, ["runs/r1/a.md", "runs/r1/deep/b.md"]);
    assert_eq!(keys(store, "runs/r1").await.len(), 3);
    assert_eq!(keys(store, "ds_").await, ["ds_1.jsonl", "ds_2.jsonl"]);
    store.delete_prefix("runs/r1/").await.unwrap();
    store.delete_prefix("runs/r1/").await.unwrap();
    assert_eq!(keys(store, "runs/").await, ["runs/r10/a.md"]);
    store.delete_prefix("ds_1").await.unwrap();
    assert_eq!(keys(store, "").await, ["ds_2.jsonl", "other", "runs/r10/a.md"]);
    assert!(matches!(store.delete_prefix("").await, Err(Error::Invalid(_))));
}

async fn old_objects_are_deleted(store: &dyn BlobStore) {
    write(store, "ds_old", &["x"]).await.unwrap();
    write(store, "other", &["x"]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    let before = Utc::now();
    tokio::time::sleep(Duration::from_millis(40)).await;
    write(store, "ds_new", &["x"]).await.unwrap();
    assert_eq!(store.delete_older("ds_", before).await.unwrap(), 1);
    assert_eq!(keys(store, "").await, ["ds_new", "other"]);
}

async fn pinned_objects_are_kept(store: &dyn BlobStore) {
    let hour = TimeDelta::hours(1);
    for key in ["ds_1.jsonl", "ds_2.jsonl", "ds_3.jsonl", "ds_4.jsonl", "ds_5.md"] {
        write(store, key, &["x"]).await.unwrap();
    }
    for key in ["ds_1.jsonl", "ds_2.jsonl", "ds_3.jsonl", "ds_5.md"] {
        store.pin(key, Utc::now() + hour).await.unwrap();
    }
    store.pin("ds_2.jsonl", Utc::now() - hour).await.unwrap();
    write(store, "ds_3.jsonl", &["new"]).await.unwrap();
    assert_eq!(keys(store, "").await.len(), 5, "a pin is not an object");
    let later = Utc::now() + hour;
    assert_eq!(store.delete_older("ds_", later).await.unwrap(), 3);
    assert_eq!(keys(store, "").await, ["ds_1.jsonl", "ds_5.md"]);

    store.pin("ds_1.jsonl", Utc::now() + TimeDelta::milliseconds(30)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(store.delete_older("ds_", later).await.unwrap(), 1, "the pin has ended");

    // Its pin goes with the object.
    store.delete_prefix("ds_5").await.unwrap();
    write(store, "ds_5.md", &["x"]).await.unwrap();
    assert_eq!(store.delete_older("ds_", later).await.unwrap(), 1);
    assert!(matches!(store.pin("ds_5.md", later).await, Err(Error::NotFound(_))));
    assert!(matches!(store.pin("../a", later).await, Err(Error::Invalid(_))));
}

/// The marks of other carrier versions on a shared directory.
#[tokio::test]
async fn a_directory_shares_pins_with_other_versions() {
    let directory = tempfile::tempdir().unwrap();
    let store = DirectoryBlobStore::new(directory.path());
    let hour = TimeDelta::hours(1);
    write(&store, "ds_1.jsonl", &["x"]).await.unwrap();
    write(&store, "ds_2.jsonl", &["x"]).await.unwrap();
    std::fs::write(directory.path().join("ds_1.pin"), "").unwrap();
    store.pin("ds_2.jsonl", Utc::now() + hour).await.unwrap();
    assert!(directory.path().join("ds_2.pin").exists());
    assert_eq!(store.delete_older("ds_", Utc::now() + hour).await.unwrap(), 0);
    assert_eq!(keys(&store, "ds_").await, ["ds_1.jsonl", "ds_2.jsonl"]);

    tokio::time::sleep(Duration::from_millis(5)).await;
    let store = store.with_open_pins_kept_for(Duration::from_millis(1));
    assert_eq!(store.delete_older("ds_", Utc::now() + hour).await.unwrap(), 1);
    let left: Vec<_> = std::fs::read_dir(directory.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left.len(), 2, "{left:?}");
    for key in ["ds_2.pin", "a.partial"] {
        assert!(matches!(write(&store, key, &["x"]).await, Err(Error::Invalid(_))), "{key}");
    }
}

async fn signed_urls_are_not_offered(store: &dyn BlobStore) {
    let ttl = Duration::from_secs(60);
    assert_eq!(store.signed_url("a", SignedMethod::Get, ttl, None).await.unwrap(), None);
    assert!(matches!(store.signed_url("../a", SignedMethod::Put, ttl, None).await, Err(Error::Invalid(_))));
}

async fn keys_are_checked(store: &dyn BlobStore) {
    for key in ["../a", "/a", "a/../b", ".hidden", "a\\b", ""] {
        assert!(matches!(write(store, key, &["x"]).await, Err(Error::Invalid(_))), "{key}");
        assert!(matches!(store.read(key).await.map(drop), Err(Error::Invalid(_))), "{key}");
    }
    assert!(matches!(store.list("../").await, Err(Error::Invalid(_))));
    assert!(matches!(store.delete_prefix("runs/../").await, Err(Error::Invalid(_))));
    assert!(matches!(store.delete_older("../", Utc::now()).await, Err(Error::Invalid(_))));
}
