//! Several writers of one run document at the same time.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{Run, RunStatus, RunnerWorkspace, StepStatus};
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use chrono::Utc;
use futures::future::join_all;

use crate::conformance;

const TTL: Duration = Duration::from_secs(60);

conformance!(
    changes_are_written_and_nothing_else,
    changed_names_are_literal,
    changes_are_fenced,
    writers_do_not_undo_each_other,
);

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

fn run(state: Value) -> Run {
    Run { state: object(state), ..Run::new("r", "w", "") }
}

async fn changes_are_written_and_nothing_else(store: Store) {
    let runs = store.runs();
    let mut first = run(json!({"set": 1, "gone": 1, "same": {"a": 1}}));
    first.routing_log = vec![json!("a")];
    first.trace_data = object(json!({"calls": [1], "tokens": 1}));
    first.step_statuses = [("s".to_owned(), StepStatus::Running), ("t".to_owned(), StepStatus::Pending)].into();
    runs.create(&first).await.unwrap();
    let read = runs.get("r").await.unwrap().unwrap();

    // Everything another writer does between the read and the write.
    let patch = json!({
        "state._pending_answer": "yes", "state.same.b": 2, "dynamic.d": {"plan": 1}, "agent_url": "http://x",
        "step_outputs.other": 1,
    });
    runs.patch("r", object(patch)).await.unwrap();
    let workspace =
        RunnerWorkspace { step_id: "s".into(), runner_id: "m".into(), dir: "/w".into(), recorded_at: Utc::now() };
    runs.add_workspace("r", &workspace).await.unwrap();

    let mut changed = read.clone();
    changed.state = object(json!({"set": 2, "new": [1], "same": {"a": 1}}));
    changed.status = RunStatus::WaitingApproval;
    changed.current_step = Some("s".into());
    changed.step_statuses = [("s".to_owned(), StepStatus::Finished)].into();
    changed.step_outputs = object(json!({"s": {"x": 1}}));
    changed.routing_log.push(json!("b"));
    changed.trace_data = object(json!({"calls": [1, 2], "tokens": 5, "errors": []}));
    runs.update_changed(&read, &changed).await.unwrap();

    let stored = runs.get("r").await.unwrap().unwrap();
    let state = json!({"set": 2, "new": [1], "same": {"a": 1, "b": 2}, "_pending_answer": "yes"});
    assert_eq!(Value::Object(stored.state), state);
    assert_eq!(Value::Object(stored.step_outputs), json!({"s": {"x": 1}, "other": 1}));
    assert_eq!(Value::Object(stored.dynamic), json!({"d": {"plan": 1}}));
    assert_eq!(Value::Object(stored.trace_data), json!({"calls": [1, 2], "tokens": 5, "errors": []}));
    assert_eq!(stored.routing_log, [json!("a"), json!("b")]);
    assert_eq!(stored.step_statuses, changed.step_statuses);
    assert_eq!((stored.status, stored.current_step.as_deref()), (RunStatus::WaitingApproval, Some("s")));
    assert_eq!((stored.agent_url.as_deref(), stored.runner_workspaces.len()), (Some("http://x"), 1));
    assert!(stored.updated_at >= read.updated_at);
}

async fn changed_names_are_literal(store: Store) {
    let runs = store.runs();
    let before = json!({"a": {"b": 1}, "a.b": 1, "$set": 1, "": 1, "kept.x": 1, "gone.x": 1, "7": 1});
    let mut first = run(before.clone());
    first.step_outputs = object(before);
    first.trace_data = object(json!({"a.b": [1]}));
    first.routing_log = vec![json!("a")];
    runs.create(&first).await.unwrap();
    let read = runs.get("r").await.unwrap().unwrap();
    runs.patch("r", object(json!({"state._pending_answer": "yes"}))).await.unwrap();

    let mut changed = read.clone();
    let names = json!({
        "a": {"b": 1}, "a.b": "$x", "$set": {"$inc": {"c.d": "$$ROOT"}}, "": 2, "kept.x": 1, "7": [1], "$new.x": null,
    });
    changed.state = object(names.clone());
    changed.step_outputs = object(names.clone());
    changed.step_statuses = [("s.1".to_owned(), StepStatus::Failed)].into();
    changed.trace_data = object(json!({"a.b": [1, "$y"]}));
    changed.routing_log.push(json!({"$z": "$z"}));
    runs.update_changed(&read, &changed).await.unwrap();

    let mut stored = runs.get("r").await.unwrap().unwrap();
    assert_eq!(stored.state.remove("_pending_answer"), Some(json!("yes")));
    assert_eq!(Value::Object(stored.state.clone()), names);
    assert_eq!(stored, Run { updated_at: stored.updated_at, ..changed });
}

async fn changes_are_fenced(store: Store) {
    let runs = store.runs();
    let read = run(json!({}));
    let changed = Run { status: RunStatus::Failed, ..read.clone() };
    assert_eq!(runs.update_changed(&read, &changed).await, Err(Error::not_found("run", "r")));
    runs.create(&read).await.unwrap();
    let held = runs.claim("r", "one", TTL, false).await.unwrap().unwrap();
    let error = runs.update_changed(&read, &changed).await.unwrap_err();
    let expected = "run 'r': write refused, loaded at epoch 0 but the run is at epoch 1";
    assert_eq!(error, Error::Conflict(expected.into()));
    // Nothing to write is refused as well: the caller must learn it is out.
    assert!(matches!(runs.update_changed(&read, &read).await, Err(Error::Conflict(_))));
    runs.update_changed(&held, &held).await.unwrap();
    assert_eq!(runs.get("r").await.unwrap().unwrap().status, RunStatus::Running);
}

/// One execution writes its projection as fast as it can while agents,
/// callbacks and people change what is theirs. Each of them is the only writer
/// of its keys, so it must always find what it wrote last.
async fn writers_do_not_undo_each_other(store: Store) {
    const EDITS: usize = 150;
    store.runs().create(&run(json!({}))).await.unwrap();
    let held = store.runs().claim("r", "one", TTL, false).await.unwrap().unwrap();
    let busy = Arc::new(AtomicBool::new(true));
    let others = (0..6).map(|writer| {
        let (runs, busy) = (store.runs(), Arc::clone(&busy));
        let key = format!("_agent_progress_{writer}");
        tokio::spawn(async move {
            let mut round = 0;
            while busy.load(Ordering::Relaxed) || round < 20 {
                round += 1;
                let fields = json!({format!("state.{key}"): round, format!("dynamic.{key}"): round});
                runs.patch("r", object(fields)).await.unwrap();
                tokio::task::yield_now().await;
                let stored = runs.get("r").await.unwrap().unwrap();
                assert_eq!(stored.state.get(&key), Some(&json!(round)), "{key} was undone");
                assert_eq!(stored.dynamic.get(&key), Some(&json!(round)), "{key} was undone");
                runs.unset_state("r", std::slice::from_ref(&key)).await.unwrap();
                tokio::task::yield_now().await;
                let stored = runs.get("r").await.unwrap().unwrap();
                assert_eq!(stored.state.get(&key), None, "{key} came back");
            }
            round
        })
    });
    let others: Vec<_> = others.collect();
    for edit in 1..=EDITS {
        let read = store.runs().get("r").await.unwrap().unwrap();
        let mut changed = read.clone();
        changed.state.insert("n".into(), json!(edit));
        // Every second write needs the literal form of the update.
        changed.state.insert(if edit % 2 == 0 { "even".into() } else { "odd.x".into() }, json!(edit));
        changed.routing_log.push(json!(edit));
        store.runs().update_changed(&read, &changed).await.unwrap();
        tokio::task::yield_now().await;
    }
    busy.store(false, Ordering::Relaxed);
    for rounds in join_all(others).await {
        assert!(rounds.unwrap() >= 20);
    }
    let stored = store.runs().get("r").await.unwrap().unwrap();
    assert_eq!(Value::Object(stored.state), json!({"n": EDITS, "even": EDITS, "odd.x": EDITS - 1}));
    assert_eq!(stored.routing_log.len(), EDITS);
    assert_eq!(stored.epoch, held.epoch);
}
