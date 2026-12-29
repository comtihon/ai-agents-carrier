use std::time::Duration;

use carrier_core::{json, Error, Value};
use carrier_store::Store;
use futures::FutureExt;

use crate::{at_once, conformance};

const SHORT: Duration = Duration::from_millis(30);

conformance!(
    values_are_kept_by_namespace,
    both_spaces_are_separate,
    set_once_has_one_winner,
    take_has_one_winner,
    expired_values_are_gone,
    unsuitable_values_are_refused,
);

async fn values_are_kept_by_namespace(store: Store) {
    for values in [store.key_values(), store.workflow_storage()] {
        let value = json!({"a.b": [1, 2.0, null], "$x": {"$oid": "y"}, "at": "2026-01-01T00:00:00Z"});
        values.set("n", "k", value.clone(), None).await.unwrap();
        values.set("n", "a", json!(null), None).await.unwrap();
        values.set("m", "k", json!(1), None).await.unwrap();
        assert_eq!(values.get("n", "k").await.unwrap(), Some(value));
        assert_eq!(values.get("n", "a").await.unwrap(), Some(Value::Null));
        assert_eq!(values.get("n", "none").await.unwrap(), None);
        assert_eq!(values.keys("n").await.unwrap(), ["a", "k"]);
        assert!(values.keys("none").await.unwrap().is_empty());
        values.set("n", "k", json!("new"), None).await.unwrap();
        assert_eq!(values.get("n", "k").await.unwrap(), Some(json!("new")));
        assert!(values.delete("n", "k").await.unwrap());
        assert!(!values.delete("n", "k").await.unwrap());
        assert_eq!(values.get("m", "k").await.unwrap(), Some(json!(1)));
    }
}

async fn both_spaces_are_separate(store: Store) {
    store.key_values().set("settings", "k", json!("internal"), None).await.unwrap();
    assert_eq!(store.workflow_storage().get("settings", "k").await.unwrap(), None);
    // A key cannot be written so that it reads like another namespace's.
    let values = store.workflow_storage();
    values.set("a", "b::c", json!(1), None).await.unwrap();
    assert_eq!(values.get("a::b", "c").await.unwrap(), None);
    assert!(!values.delete("a::b", "c").await.unwrap());
}

async fn set_once_has_one_winner(store: Store) {
    let results = at_once(16, |i| {
        let values = store.key_values();
        async move { values.set_once("n", "k", json!(i), None).await.unwrap() }.boxed()
    })
    .await;
    let winner = results.iter().position(|won| *won).unwrap();
    assert_eq!(results.iter().filter(|won| **won).count(), 1);
    assert_eq!(store.key_values().get("n", "k").await.unwrap(), Some(json!(winner)));
}

async fn take_has_one_winner(store: Store) {
    store.key_values().set("n", "k", json!("token"), None).await.unwrap();
    let results = at_once(16, |_| {
        let values = store.key_values();
        async move { values.take("n", "k").await.unwrap() }.boxed()
    })
    .await;
    assert_eq!(results.into_iter().flatten().collect::<Vec<_>>(), [json!("token")]);
}

async fn expired_values_are_gone(store: Store) {
    let values = store.key_values();
    for key in ["get", "take", "once", "kept"] {
        values.set("n", key, json!(1), Some(SHORT)).await.unwrap();
    }
    values.set("n", "kept", json!(2), None).await.unwrap();
    values.set("n", "alive", json!(1), Some(Duration::from_secs(60))).await.unwrap();
    assert!(!values.set_once("n", "kept", json!(3), None).await.unwrap());
    tokio::time::sleep(SHORT * 2).await;
    assert_eq!(values.get("n", "get").await.unwrap(), None);
    assert_eq!(values.take("n", "take").await.unwrap(), None);
    assert_eq!(values.keys("n").await.unwrap(), ["alive", "kept"], "a value set again without a ttl stays");
    let results = at_once(8, |i| {
        let values = store.key_values();
        async move { values.set_once("n", "once", json!(i), Some(Duration::from_secs(60))).await.unwrap() }.boxed()
    })
    .await;
    assert_eq!(results.iter().filter(|won| **won).count(), 1);
}

async fn unsuitable_values_are_refused(store: Store) {
    let values = store.key_values();
    for value in [json!("x".repeat(600 * 1024)), json!({"n": u64::MAX})] {
        assert!(matches!(values.set("n", "k", value.clone(), None).await, Err(Error::Invalid(_))));
        assert!(matches!(values.set_once("n", "k", value, None).await, Err(Error::Invalid(_))));
    }
    assert_eq!(values.get("n", "k").await.unwrap(), None);
}
