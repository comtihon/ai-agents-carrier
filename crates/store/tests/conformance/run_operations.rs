//! Operations on runs that go beyond reading and writing one.

use std::time::Duration;

use carrier_core::model::{Run, RunStatus};
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use chrono::{TimeDelta, Utc};
use futures::FutureExt;

use crate::{at_once, conformance};

const TTL: Duration = Duration::from_secs(60);

conformance!(
    state_keys_are_removed_literally,
    concurrent_removals_all_count,
    runs_are_found_by_their_state,
    active_runs_are_counted_by_trigger,
    an_ended_run_is_nobodys,
    a_run_ends_once,
    the_grace_of_unowned_runs_is_configurable,
);

fn run(id: &str, status: RunStatus, state: Value) -> Run {
    Run { status, state: state.as_object().unwrap().clone(), ..Run::new(id, "w", "") }
}

fn names(keys: &[&str]) -> Vec<String> {
    keys.iter().map(|key| (*key).to_owned()).collect()
}

async fn state_keys_are_removed_literally(store: Store) {
    let runs = store.runs();
    let state = json!({
        "a": {"b": 1, "keep": 2}, "a.b": "flat", "$set": 1, "$a.b": 1, "": "empty", "plain": [1], "other": 1.0,
        "at": "2026-01-01T00:00:00Z", "big": i64::MAX,
    });
    runs.create(&run("r", RunStatus::Running, state)).await.unwrap();
    runs.unset_state("r", &names(&["a.b", "$set", "", "plain", "absent", "a.keep"])).await.unwrap();
    runs.unset_state("r", &[]).await.unwrap();
    let expected = json!({
        "a": {"b": 1, "keep": 2}, "$a.b": 1, "other": 1.0, "at": "2026-01-01T00:00:00Z", "big": i64::MAX,
    });
    let stored = runs.get("r").await.unwrap().unwrap();
    assert_eq!(Value::Object(stored.state), expected);
    runs.unset_state("r", &names(&["a", "$a.b", "other", "at", "big"])).await.unwrap();
    assert_eq!(runs.get("r").await.unwrap().unwrap().state, Object::new());
    assert_eq!(runs.unset_state("none", &names(&["a"])).await, Err(Error::not_found("run", "none")));
}

async fn concurrent_removals_all_count(store: Store) {
    let keys: Vec<_> = (0..12).map(|i| format!("k.{i}")).collect();
    let state = keys.iter().map(|key| (key.clone(), json!(1))).chain([("kept".into(), json!(1))]).collect();
    store.runs().create(&run("r", RunStatus::Running, Value::Object(state))).await.unwrap();
    at_once(12, |i| {
        let (runs, key) = (store.runs(), keys[i].clone());
        async move { runs.unset_state("r", &[key]).await.unwrap() }.boxed()
    })
    .await;
    assert_eq!(Value::Object(store.runs().get("r").await.unwrap().unwrap().state), json!({"kept": 1}));
}

async fn runs_are_found_by_their_state(store: Store) {
    let runs = store.runs();
    let now = Utc::now();
    for (id, status, age, state) in [
        ("old", RunStatus::WaitingApproval, 20, json!({"ts": "1.2", "extra": "full"})),
        ("new", RunStatus::WaitingAgent, 10, json!({"ts": "1.2", "extra": "full"})),
        ("done", RunStatus::Completed, 0, json!({"ts": "1.2", "end": "x"})),
        ("list", RunStatus::Running, 0, json!({"ts": ["1.2"]})),
        ("nested", RunStatus::Running, 0, json!({"a": {"b": "deep"}, "n": 1, "flag": true})),
        ("flat", RunStatus::Running, 5, json!({"a.b": "flat", "$x": "dollar", "": "empty", "nothing": null})),
    ] {
        let created_at = now - TimeDelta::seconds(age);
        runs.create(&Run { created_at, ..run(id, status, state) }).await.unwrap();
    }
    for (key, value, expected) in [
        ("ts", json!("1.2"), Some("new")),
        ("ts", json!("1.3"), None),
        ("end", json!("x"), None),
        ("a.b", json!("deep"), None),
        ("a.b", json!("flat"), Some("flat")),
        ("$x", json!("dollar"), Some("flat")),
        ("", json!("empty"), Some("flat")),
        ("n", json!(1.0), Some("nested")),
        ("n", json!("1"), None),
        ("flag", json!(true), Some("nested")),
        ("flag", json!(1), None),
        ("nothing", json!(null), Some("flat")),
        ("absent", json!(null), None),
    ] {
        let found = runs.find_waiting_by_state(key, &value).await.unwrap();
        assert_eq!(found.as_ref().map(|run| run.id.as_str()), expected, "{key} = {value}");
        if expected == Some("new") {
            assert_eq!(found.unwrap().state["extra"], "full", "the whole run, not a summary");
        }
    }
    assert!(matches!(runs.find_waiting_by_state("ts", &json!(["1.2"])).await, Err(Error::Invalid(_))));
}

async fn active_runs_are_counted_by_trigger(store: Store) {
    let runs = store.runs();
    for (id, workflow, status, trigger) in [
        ("1", "w", RunStatus::Running, Some("cron:s.1:a")),
        ("2", "w", RunStatus::WaitingQuota, Some("cron:s.1:b")),
        ("3", "w", RunStatus::Failed, Some("cron:s.1:c")),
        ("4", "w", RunStatus::Running, Some("cron:sx1:d")),
        ("5", "x", RunStatus::Running, Some("cron:s.1:a")),
        ("6", "w", RunStatus::Running, None),
    ] {
        let trigger_message_id = trigger.map(str::to_owned);
        let run = Run { trigger_message_id, graph_id: workflow.into(), ..run(id, status, json!({})) };
        runs.create(&run).await.unwrap();
    }
    for (workflow, prefix, expected) in
        [("w", "cron:s.1:", 2), ("w", "cron:", 3), ("w", "ron:", 0), ("x", "cron:s.1:", 1), ("none", "cron:", 0)]
    {
        assert_eq!(runs.count_active_triggered(workflow, prefix).await.unwrap(), expected, "{workflow} {prefix}");
    }
}

async fn an_ended_run_is_nobodys(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", RunStatus::Running, json!({"a": 1}))).await.unwrap();
    let held = runs.claim("r", "one", TTL, false).await.unwrap().unwrap();
    let ended = runs.finish("r", RunStatus::Cancelled, Some("stopped")).await.unwrap().unwrap();
    assert_eq!((ended.status, ended.epoch), (RunStatus::Cancelled, held.epoch + 1));
    assert_eq!((ended.owner_id.as_deref(), ended.lease_expires_at), (None, None));
    assert_eq!(Value::Object(ended.state.clone()), json!({"a": 1, "error": "stopped"}));
    assert!(ended.updated_at >= held.updated_at);
    assert_eq!(runs.get("r").await.unwrap().unwrap(), ended);

    assert!(matches!(runs.update_changed(&held, &held).await, Err(Error::Conflict(_))), "whoever held it cannot write");
    assert!(!runs.renew("r", "one", held.epoch, TTL).await.unwrap());
    assert_eq!(runs.finish("r", RunStatus::Failed, Some("late")).await.unwrap(), None);
    assert_eq!(runs.finish("none", RunStatus::Failed, None).await.unwrap(), None);
    assert_eq!(runs.get("r").await.unwrap().unwrap(), ended);

    runs.create(&run("s", RunStatus::WaitingApproval, json!({"error": "earlier"}))).await.unwrap();
    for status in RunStatus::INCOMPLETE {
        assert!(matches!(runs.finish("s", status, None).await, Err(Error::Invalid(_))), "{status:?}");
    }
    let ended = runs.finish("s", RunStatus::Completed, None).await.unwrap().unwrap();
    assert_eq!(ended.state["error"], "earlier");
}

async fn a_run_ends_once(store: Store) {
    store.runs().create(&run("r", RunStatus::Running, json!({}))).await.unwrap();
    let ended = at_once(12, |_| {
        let runs = store.runs();
        async move { runs.finish("r", RunStatus::Cancelled, None).await.unwrap() }.boxed()
    })
    .await;
    assert_eq!(ended.iter().flatten().count(), 1);
    assert_eq!(store.runs().get("r").await.unwrap().unwrap().epoch, 1);
}

async fn the_grace_of_unowned_runs_is_configurable(store: Store) {
    store.runs().create(&run("r", RunStatus::Running, json!({}))).await.unwrap();
    let found = |store: Store, seconds| async move {
        store.runs().abandoned(Utc::now() + TimeDelta::seconds(seconds), 10).await.unwrap().len()
    };
    assert_eq!((found(store.clone(), 50).await, found(store.clone(), 70).await), (0, 1));
    let patient = store.clone().with_unowned_grace(Duration::from_secs(600));
    assert_eq!((found(patient.clone(), 590).await, found(patient, 610).await), (0, 1));
    assert_eq!(found(store.clone().with_unowned_grace(Duration::ZERO), 1).await, 1);
    assert_eq!(found(store.with_unowned_grace(Duration::MAX), 3600).await, 0);
}
