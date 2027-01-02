use carrier_core::model::{Document, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use serde::{Deserialize, Serialize};

use crate::{at_once, conformance};

conformance!(
    definitions_are_stored_whole,
    insert_refuses_a_taken_id,
    replace_if_compares_and_swaps,
    a_version_is_replaced_once,
    counters_add_up,
    find_matches_fields,
    a_session_that_says_nothing_is_found_by_its_owner_only,
    only_a_full_list_tells_of_what_cannot_be_read,
    unique_names_are_enforced,
    repositories_of_one_type_share_data,
    unsuitable_documents_are_refused,
);

/// Stored in `teams`, whose names are unique.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Team {
    id: String,
    name: String,
}

impl Document for Team {
    const COLLECTION: &'static str = "teams";
    const KIND: &'static str = "team";
    fn id(&self) -> &str {
        &self.id
    }
}

fn team(id: &str, name: &str) -> Team {
    Team { id: id.into(), name: name.into() }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Item {
    id: String,
    version: u32,
    #[serde(default)]
    changed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    source: Value,
}

impl Document for Item {
    const COLLECTION: &'static str = "items";
    const KIND: &'static str = "item";
    fn id(&self) -> &str {
        &self.id
    }
}

fn item(id: &str, version: u32) -> Item {
    Item { id: id.into(), version, changed_at: None, source: Value::Null }
}

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

/// In the collection of [`Item`], which cannot read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Broken {
    id: String,
    version: String,
}

impl Document for Broken {
    const COLLECTION: &'static str = "items";
    const KIND: &'static str = "item";
    fn id(&self) -> &str {
        &self.id
    }
}

async fn only_a_full_list_tells_of_what_cannot_be_read(store: Store) {
    let items = store.repository::<Item>();
    items.put(&item("a", 1)).await.unwrap();
    assert_eq!(items.list_all().await.unwrap(), [item("a", 1)]);
    store.repository::<Broken>().put(&Broken { id: "b".into(), version: "x".into() }).await.unwrap();
    assert_eq!(items.list().await.unwrap(), [item("a", 1)]);
    assert!(items.list_all().await.is_err());
}

async fn definitions_are_stored_whole(store: Store) {
    let workflows = store.repository::<WorkflowDefinition>();
    let definition: WorkflowDefinition = serde_json::from_value(json!({
        "id": "w", "name": "W", "created_at": "2026-01-01T00:00:00.123Z", "updated_at": "2026-01-02T00:00:00Z",
        "steps": [{
            "id": "s", "type": "http", "headers": {"X.Y": "1", "$ref": "z"}, "json": {"$oid": "1"},
            "timeout_seconds": 5, "ratio": 2.0, "routes": [{"when": "a > 1", "next": "s", "wait_seconds": 1}],
        }],
        "visibility": "team", "team_id": "t", "keep_runs": 5,
        "grants": [{"id": "g", "grantee_type": "user", "grantee_id": "u", "granted_at": "2026-01-01T00:00:00Z"}],
    }))
    .unwrap();
    assert_eq!(workflows.get("w").await.unwrap(), None);
    workflows.put(&definition).await.unwrap();
    assert_eq!(workflows.get("w").await.unwrap(), Some(definition.clone()));
    let renamed = WorkflowDefinition { name: "New".into(), keep_runs: None, ..definition };
    workflows.put(&renamed).await.unwrap();
    assert_eq!(workflows.list().await.unwrap(), [renamed]);
    assert!(workflows.delete("w").await.unwrap());
    assert!(!workflows.delete("w").await.unwrap());
    assert!(workflows.list().await.unwrap().is_empty());
}

async fn insert_refuses_a_taken_id(store: Store) {
    let results = at_once(8, |i| {
        let items = store.repository::<Item>();
        async move { items.insert(&item("a", i as u32)).await }.boxed()
    })
    .await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let error = results.into_iter().find_map(Result::err).unwrap();
    assert_eq!(error, Error::Conflict("item 'a' already exists".into()));
}

async fn replace_if_compares_and_swaps(store: Store) {
    let items = store.repository::<Item>();
    assert!(!items.replace_if(&item("a", 1), "version", &json!(0)).await.unwrap(), "nothing stored");
    items.put(&item("a", 0)).await.unwrap();
    items.put(&item("b", 0)).await.unwrap();
    let results = at_once(8, |i| {
        let items = store.repository::<Item>();
        async move { items.replace_if(&item("a", 1 + i as u32), "version", &json!(0)).await.unwrap() }.boxed()
    })
    .await;
    assert_eq!(results.iter().filter(|replaced| **replaced).count(), 1);
    assert_eq!(items.get("b").await.unwrap().unwrap().version, 0);

    // A date is compared as one, whatever its text form and precision.
    let first: DateTime<Utc> = "2026-01-01T00:00:00.123456789Z".parse().unwrap();
    items.put(&Item { changed_at: Some(first), ..item("c", 1) }).await.unwrap();
    let next = Item { changed_at: None, ..item("c", 2) };
    assert!(!items.replace_if(&next, "changed_at", &json!(null)).await.unwrap());
    assert!(items.replace_if(&next, "changed_at", &json!(first)).await.unwrap());
    assert!(items.replace_if(&item("c", 3), "changed_at", &json!(null)).await.unwrap());
}

async fn a_version_is_replaced_once(store: Store) {
    let items = store.repository::<Item>();
    assert!(items.get_versioned("a").await.unwrap().is_none());
    items.insert(&item("a", 0)).await.unwrap();
    let read = items.get_versioned("a").await.unwrap().unwrap();
    assert_eq!(read.item, item("a", 0));
    let results = at_once(8, |i| {
        let (items, version) = (store.repository::<Item>(), read.version.clone());
        async move { items.replace_version(&item("a", 1 + i as u32), &version).await.unwrap() }.boxed()
    })
    .await;
    assert_eq!(results.iter().filter(|replaced| **replaced).count(), 1);

    // Every kind of write makes a new version, also one that changes nothing.
    let version = || async { items.get_versioned("a").await.unwrap().unwrap().version };
    let before = version().await;
    items.put(&item("a", 1)).await.unwrap();
    let put = version().await;
    assert!(items.replace_if(&item("a", 1), "version", &json!(1)).await.unwrap());
    for outdated in [&before, &put, &json!(null)] {
        assert!(!items.replace_version(&item("a", 9), outdated).await.unwrap());
    }
    items.delete("a").await.unwrap();
    assert!(!items.replace_version(&item("a", 9), &json!(null)).await.unwrap());
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Tally {
    id: String,
    label: String,
    hits: i64,
    bytes: u64,
}

impl Document for Tally {
    const COLLECTION: &'static str = "tallies";
    const KIND: &'static str = "tally";
    fn id(&self) -> &str {
        &self.id
    }
}

async fn counters_add_up(store: Store) {
    let tallies = store.repository::<Tally>();
    let tally = |label: &str, hits, bytes| Tally { id: "a".into(), label: label.into(), hits, bytes };
    let results = at_once(20, |i| {
        let tallies = store.repository::<Tally>();
        async move { tallies.add(&tally("first", 1, i as u64), &["hits", "bytes"]).await }.boxed()
    })
    .await;
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(tallies.list().await.unwrap(), [tally("first", 20, 190)]);
    // Less, and more than 32 bits; what is no counter stays.
    let version = tallies.get_versioned("a").await.unwrap().unwrap().version;
    tallies.add(&tally("second", -5, 1 << 40), &["hits", "bytes"]).await.unwrap();
    assert_eq!(tallies.get("a").await.unwrap(), Some(tally("first", 15, 190 + (1 << 40))));
    assert!(!tallies.replace_version(&tally("late", 0, 0), &version).await.unwrap(), "it is another version now");
    assert!(tallies.add(&tally("x", 1, 1), &["label"]).await.is_err());
}

async fn find_matches_fields(store: Store) {
    let items = store.repository::<Item>();
    let from = |id, version, repo: &str| Item { source: json!({"repo": repo, "tags": ["x", id]}), ..item(id, version) };
    for item in [from("b", 1, "r"), from("a", 1, "r"), from("c", 2, "r"), item("d", 1)] {
        items.put(&item).await.unwrap();
    }
    for (filter, expected) in [
        (json!({}), "abcd"),
        (json!({"version": 1}), "abd"),
        (json!({"version": 1, "source.repo": "r"}), "ab"),
        (json!({"source.repo": null}), "d"),
        (json!({"source.tags": "x"}), "abc"),
        (json!({"id": "c"}), "c"),
        (json!({"version": "1"}), ""),
    ] {
        let found = items.find(object(filter.clone())).await.unwrap();
        assert_eq!(found.iter().map(|i| i.id.as_str()).collect::<String>(), expected, "{filter}");
    }
    for filter in [json!({"$where": "1"}), json!({"version": {"$gt": 0}})] {
        assert!(matches!(items.find(object(filter)).await, Err(Error::Invalid(_))));
    }
}

/// A session of the chat as it is stored, also from before it could be shared.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    id: String,
    #[serde(flatten)]
    fields: Object,
}

impl Document for Session {
    const COLLECTION: &'static str = "chat_sessions";
    const KIND: &'static str = "chat session";

    fn id(&self) -> &str {
        &self.id
    }
}

/// The filters the chat finds shared sessions with.
async fn a_session_that_says_nothing_is_found_by_its_owner_only(store: Store) {
    let sessions = store.repository::<Session>();
    for (id, fields) in [
        ("old", json!({ "owner": "ann" })),
        ("private", json!({ "owner": "ann", "visibility": "private", "team_id": null })),
        ("red", json!({ "owner": "ann", "visibility": "team", "team_id": "red" })),
        ("blue", json!({ "owner": "bob", "visibility": "team", "team_id": "blue" })),
        ("public", json!({ "owner": "bob", "visibility": "public" })),
    ] {
        sessions.insert(&Session { id: id.into(), fields: object(fields) }).await.unwrap();
    }
    for (filter, expected) in [
        (json!({ "owner": "ann" }), vec!["old", "private", "red"]),
        (json!({ "visibility": "public" }), vec!["public"]),
        (json!({ "visibility": "team" }), vec!["blue", "red"]),
        (json!({ "visibility": "team", "team_id": "red" }), vec!["red"]),
    ] {
        let mut found: Vec<String> =
            sessions.find(object(filter.clone())).await.unwrap().into_iter().map(|session| session.id).collect();
        found.sort();
        assert_eq!(found, expected, "{filter}");
    }
}

async fn unique_names_are_enforced(store: Store) {
    let teams = store.repository::<Team>();
    teams.insert(&team("1", "Core")).await.unwrap();
    teams.insert(&team("2", "Web")).await.unwrap();
    let taken = |id: &str| Error::Conflict(format!("team '{id}': another one has the same name"));
    assert_eq!(teams.insert(&team("3", "Core")).await, Err(taken("3")));
    assert_eq!(teams.put(&team("2", "Core")).await, Err(taken("2")));
    assert_eq!(teams.replace_if(&team("2", "Core"), "name", &json!("Web")).await, Err(taken("2")));
    teams.put(&team("1", "Core")).await.unwrap();
    assert_eq!(teams.list().await.unwrap(), [team("1", "Core"), team("2", "Web")]);
}

async fn repositories_of_one_type_share_data(store: Store) {
    store.repository::<Item>().put(&item("a", 1)).await.unwrap();
    assert_eq!(store.clone().repository::<Item>().list().await.unwrap(), [item("a", 1)]);
    assert!(store.repository::<Team>().list().await.unwrap().is_empty());
}

async fn unsuitable_documents_are_refused(store: Store) {
    let items: std::sync::Arc<dyn Repository<Item>> = store.repository();
    let error = items.put(&Item { source: json!({"n": u64::MAX}), ..item("a", 1) }).await.unwrap_err();
    assert!(error.to_string().starts_with("item 'a' cannot be stored: the integer 18446744073709551615"), "{error}");
}
