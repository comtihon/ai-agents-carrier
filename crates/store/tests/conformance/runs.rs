use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use carrier_core::model::{Run, RunKind, RunPause, RunStatus, RunnerWorkspace, StepStatus, WaitingTransition};
use carrier_core::ports::RunFilter;
use carrier_core::{json, Error, Object, Value};
use carrier_store::Store;
use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;

use crate::{at_once, conformance};

const TTL: Duration = Duration::from_secs(60);

conformance!(
    a_run_survives_the_round_trip,
    awkward_state_is_kept,
    an_update_leaves_ownership_alone,
    a_trigger_starts_one_run,
    concurrent_triggers_start_one_run,
    only_one_caller_transitions,
    claims_respect_live_leases,
    concurrent_claims_have_one_winner,
    leases_are_renewed_and_released_by_their_holder,
    a_handed_over_run_is_abandoned_at_once,
    abandoned_runs_are_found,
    recoveries_are_counted,
    patch_changes_single_fields,
    a_mark_changes_with_the_fields_it_is_of,
    workspaces_are_kept_apart_from_updates,
    lists_filter_page_and_count,
    lists_leave_out_heavy_fields,
    groups_count_by_status,
    runs_are_found_by_commit,
    prune_keeps_the_newest_finished,
    only_an_ended_run_nobody_holds_is_deleted,
);

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

/// A moment in database precision.
fn moment(second: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_760_000_000 + second, 123_000_000).unwrap()
}

/// `id` created `age` seconds before the others.
fn run(id: &str, workflow: &str, status: RunStatus, age: i64) -> Run {
    Run { status, created_at: moment(-age), ..Run::new(id, workflow, format!("Request {id}")) }
}

fn ids(runs: &[Run]) -> Vec<&str> {
    runs.iter().map(|run| run.id.as_str()).collect()
}

fn full_run() -> Run {
    Run {
        status: RunStatus::WaitingQuota,
        parent_run_id: Some("p".into()),
        kind: RunKind::Job,
        agent_url: Some("http://agent".into()),
        workflow_definition: Some(json!({"id": "w", "created_at": "2026-01-01T00:00:00Z"})),
        state: object(json!({"n": 1, "f": 1.0, "list": [1, null], "at": "2026-01-01T00:00:00Z"})),
        current_step: Some("s".into()),
        step_statuses: BTreeMap::from([("s".into(), StepStatus::WaitingQuota)]),
        step_inputs: object(json!({"s": {}})),
        step_outputs: object(json!({"s": {"a": "b"}})),
        waiting_transition: Some(WaitingTransition {
            source: "a".into(),
            target: "b".into(),
            wait_seconds: 5.0,
            started_at: moment(1),
        }),
        pause: Some(RunPause {
            reason: "usage_limit".into(),
            step_id: "s".into(),
            key: Some("agent:a".into()),
            job_ids: vec!["j".into()],
            agent_id: None,
            message: "limit".into(),
            resets_at: Some(moment(2)),
            resume_at: moment(3),
            since: moment(4),
            waits: 2,
        }),
        routing_log: vec![json!({"event": "route", "node": "a"})],
        dynamic: object(json!({"d": {"jobs": []}})),
        langsmith_run_id: Some("l".into()),
        trace_data: object(json!({"t": 1})),
        recovery_attempts: 3,
        last_recovery_at: Some(moment(5)),
        trigger_message_id: Some("topic/1".into()),
        pr_head_dedup_key: Some("o/r:1:abc".into()),
        ..run("full", "w", RunStatus::WaitingQuota, 0)
    }
}

async fn a_run_survives_the_round_trip(store: Store) {
    let runs = store.runs();
    let run = full_run();
    let started = Utc::now() - TimeDelta::milliseconds(1);
    runs.create(&run).await.unwrap();
    let stored = runs.get("full").await.unwrap().unwrap();
    assert!(stored.updated_at >= started, "a write updates updated_at");
    assert_eq!(stored, Run { updated_at: stored.updated_at, ..run.clone() });

    let error = runs.create(&Run { trigger_message_id: None, pr_head_dedup_key: None, ..run }).await.unwrap_err();
    assert_eq!(error, Error::Conflict("run 'full' already exists".into()));
    assert!(runs.delete("full").await.unwrap());
    assert!(!runs.delete("full").await.unwrap());
    assert_eq!(runs.get("full").await.unwrap(), None);
}

async fn awkward_state_is_kept(store: Store) {
    let runs = store.runs();
    let state = object(json!({
        "a.b": {"c.d": 1, "$set": {"$x": 1}, "": "empty"},
        "$top": 1,
        "$oid": "not an id",
        "nested": {"$oid": "not an id", "$date": 5, "$numberInt": "7"},
        "int": i64::MAX, "small": -1, "whole": 3.0, "digits": 0.1 + 0.2,
        "text": "2026-01-01T00:00:00Z", "unicode": "\u{1F600}\0",
    }));
    let read = run("r", "w", RunStatus::Running, 0);
    runs.create(&read).await.unwrap();
    let run = Run { state: state.clone(), step_outputs: state.clone(), ..read.clone() };
    runs.update_changed(&read, &run).await.unwrap();
    let stored = runs.get("r").await.unwrap().unwrap();
    assert_eq!(stored.state, state);
    assert_eq!(stored.step_outputs, state);
    assert!(stored.state["whole"].is_f64() && stored.state["small"].is_i64());

    // A display copy may lose digits, a run may not fail over it.
    let big = Run { state: object(json!({"big": u64::MAX})), ..run.clone() };
    runs.update_changed(&run, &big).await.unwrap();
    assert_eq!(runs.get("r").await.unwrap().unwrap().state["big"], json!(u64::MAX as f64));
}

async fn an_update_leaves_ownership_alone(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::Running, 0)).await.unwrap();
    let claimed = runs.claim("r", "one", TTL, false).await.unwrap().unwrap();
    let mut mine = Run { owner_id: None, lease_expires_at: None, heartbeat_at: None, ..claimed.clone() };
    mine.current_step = Some("s".into());
    runs.update_changed(&claimed, &mine).await.unwrap();
    let stored = runs.get("r").await.unwrap().unwrap();
    assert_eq!(stored.current_step.as_deref(), Some("s"));
    assert_eq!(stored.owner_id.as_deref(), Some("one"));
    assert_eq!(stored.epoch, 1);
    assert!(stored.lease_expires_at.is_some() && stored.heartbeat_at.is_some());
}

async fn a_trigger_starts_one_run(store: Store) {
    let runs = store.runs();
    let triggered = |id: &str, workflow: &str| Run {
        trigger_message_id: Some("t/1".into()),
        ..run(id, workflow, RunStatus::Completed, 0)
    };
    runs.create(&triggered("a", "w")).await.unwrap();
    let error = runs.create(&triggered("b", "w")).await.unwrap_err();
    assert_eq!(error, Error::Conflict("workflow 'w' already has a run for message t/1".into()));
    runs.create(&triggered("c", "other")).await.unwrap();

    let pushed = |id: &str, sha: &str| Run {
        pr_head_dedup_key: Some(format!("o/r:1:{sha}")),
        ..run(id, "w", RunStatus::Failed, 0)
    };
    runs.create(&pushed("d", "abc")).await.unwrap();
    let error = runs.create(&pushed("e", "abc")).await.unwrap_err();
    assert_eq!(error, Error::Conflict("workflow 'w' already has a run for o/r:1:abc".into()));
    runs.create(&pushed("f", "def")).await.unwrap();
    // Without a key there is nothing to be unique about.
    runs.create(&run("g", "w", RunStatus::Running, 0)).await.unwrap();
    runs.create(&run("h", "w", RunStatus::Running, 0)).await.unwrap();
}

async fn concurrent_triggers_start_one_run(store: Store) {
    let results = at_once(16, |i| {
        let runs = store.runs();
        let new = Run { trigger_message_id: Some("t".into()), ..run(&i.to_string(), "w", RunStatus::Running, 0) };
        async move { runs.create(&new).await }.boxed()
    })
    .await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| matches!(e, Error::Conflict(_))));
}

async fn only_one_caller_transitions(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::WaitingApproval, 0)).await.unwrap();
    let other = [RunStatus::WaitingQuota, RunStatus::Failed];
    assert_eq!(runs.transition("r", &other, RunStatus::Running).await.unwrap(), None);
    assert_eq!(runs.transition("none", &RunStatus::INCOMPLETE, RunStatus::Running).await.unwrap(), None);
    let results = at_once(16, |_| {
        let runs = store.runs();
        async move { runs.transition("r", &[RunStatus::WaitingApproval], RunStatus::Running).await.unwrap() }.boxed()
    })
    .await;
    let won: Vec<_> = results.into_iter().flatten().collect();
    assert_eq!(won.len(), 1);
    assert_eq!(won[0].status, RunStatus::Running);
}

async fn claims_respect_live_leases(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::WaitingAgent, 0)).await.unwrap();
    let claimed = runs.claim("r", "one", TTL, false).await.unwrap().unwrap();
    assert_eq!((claimed.epoch, claimed.owner_id.as_deref()), (1, Some("one")));
    assert!(claimed.lease_expires_at.unwrap() > Utc::now() + TimeDelta::seconds(50));
    assert_eq!(runs.claim("r", "two", TTL, false).await.unwrap(), None);
    assert_eq!(runs.claim("r", "one", TTL, false).await.unwrap().unwrap().epoch, 2, "its own again");
    let forced = runs.claim("r", "two", TTL, true).await.unwrap().unwrap();
    assert_eq!((forced.epoch, forced.owner_id.as_deref()), (3, Some("two")));

    runs.claim("r", "two", Duration::from_millis(5), false).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let taken = runs.claim("r", "three", TTL, false).await.unwrap().unwrap();
    assert_eq!((taken.epoch, taken.owner_id.as_deref()), (5, Some("three")), "an expired lease protects nobody");

    runs.create(&run("done", "w", RunStatus::Completed, 0)).await.unwrap();
    assert_eq!(runs.claim("done", "one", TTL, true).await.unwrap(), None, "finished runs are not executed");
    assert_eq!(runs.claim("none", "one", TTL, true).await.unwrap(), None);
}

async fn concurrent_claims_have_one_winner(store: Store) {
    store.runs().create(&run("r", "w", RunStatus::Running, 0)).await.unwrap();
    let results = at_once(16, |i| {
        let runs = store.runs();
        async move { runs.claim("r", &format!("owner-{i}"), TTL, false).await.unwrap() }.boxed()
    })
    .await;
    let won: Vec<_> = results.into_iter().flatten().collect();
    assert_eq!(won.len(), 1);
    assert_eq!(store.runs().get("r").await.unwrap().unwrap().owner_id, won[0].owner_id);
}

async fn leases_are_renewed_and_released_by_their_holder(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::Running, 0)).await.unwrap();
    let epoch = runs.claim("r", "one", Duration::from_secs(1), false).await.unwrap().unwrap().epoch;
    assert!(runs.renew("r", "one", epoch, TTL).await.unwrap());
    let renewed = runs.get("r").await.unwrap().unwrap().lease_expires_at.unwrap();
    assert!(renewed > Utc::now() + TimeDelta::seconds(50));
    for (owner, epoch) in [("two", epoch), ("one", epoch + 1), ("one", 0)] {
        assert!(!runs.renew("r", owner, epoch, TTL).await.unwrap(), "{owner} at {epoch}");
        assert!(!runs.release("r", owner, epoch, false).await.unwrap(), "{owner} at {epoch}");
    }
    assert!(runs.release("r", "one", epoch, false).await.unwrap());
    let released = runs.get("r").await.unwrap().unwrap();
    assert_eq!((released.owner_id, released.lease_expires_at, released.epoch), (None, None, epoch));
    assert!(!runs.renew("r", "one", epoch, TTL).await.unwrap());
}

async fn a_handed_over_run_is_abandoned_at_once(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::Running, 0)).await.unwrap();
    let epoch = runs.claim("r", "one", TTL, false).await.unwrap().unwrap().epoch;
    assert!(runs.abandoned(Utc::now(), 10).await.unwrap().is_empty());
    assert!(runs.release("r", "one", epoch, true).await.unwrap());
    let abandoned = runs.abandoned(Utc::now(), 10).await.unwrap();
    assert_eq!((abandoned.len(), abandoned[0].owner_id.as_deref()), (1, Some("one")));
    assert!(runs.claim("r", "two", TTL, false).await.unwrap().is_some());
    assert!(runs.abandoned(Utc::now(), 10).await.unwrap().is_empty());
    assert!(!runs.renew("r", "one", epoch, TTL).await.unwrap(), "the old owner is fenced out");
}

async fn abandoned_runs_are_found(store: Store) {
    let runs = store.runs();
    for (id, status, kind) in [
        ("crashed", RunStatus::Running, RunKind::Workflow),
        ("crashed-later", RunStatus::Running, RunKind::Workflow),
        ("waiting", RunStatus::WaitingApproval, RunKind::Workflow),
        ("job", RunStatus::Running, RunKind::Job),
        ("unowned", RunStatus::Running, RunKind::Workflow),
    ] {
        runs.create(&Run { kind, ..run(id, "w", status, 0) }).await.unwrap();
        if id != "unowned" {
            runs.claim(id, "one", TTL, false).await.unwrap().unwrap();
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let now = Utc::now();
    assert!(runs.abandoned(now, 10).await.unwrap().is_empty(), "leases are alive, the unowned run is fresh");
    let later = now + TimeDelta::seconds(120);
    let found = runs.abandoned(later, 10).await.unwrap();
    assert_eq!(ids(&found), ["crashed", "crashed-later", "waiting", "unowned"], "the longest abandoned first");
    assert_eq!(runs.abandoned(later, 1).await.unwrap().len(), 1);
}

async fn recoveries_are_counted(store: Store) {
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::Running, 0)).await.unwrap();
    assert_eq!(runs.count_recovery("r").await.unwrap(), 1);
    assert_eq!(runs.count_recovery("r").await.unwrap(), 2);
    assert!(runs.get("r").await.unwrap().unwrap().last_recovery_at.is_some());
    assert!(matches!(runs.count_recovery("none").await, Err(Error::NotFound(_))));
}

async fn a_mark_changes_with_the_fields_it_is_of(store: Store) {
    const FIELDS: [&str; 2] = ["status", "dynamic.work.jobs.status"];
    let runs = store.runs();
    runs.create(&run("r", "w", RunStatus::Running, 0)).await.unwrap();
    let mark = async || runs.mark_of("r", &FIELDS).await.unwrap().unwrap();
    let job = |status: &str, title: &str| {
        object(json!({ "dynamic.work": { "jobs": [{ "status": status, "title": title }] } }))
    };
    runs.patch("r", job("running", "a")).await.unwrap();
    let first = mark().await;
    runs.patch("r", job("running", "b")).await.unwrap();
    assert_eq!(mark().await, first);
    runs.patch("r", job("finished", "b")).await.unwrap();
    assert_ne!(mark().await, first);
    assert_eq!(runs.mark_of("none", &FIELDS).await.unwrap(), None);
}

async fn patch_changes_single_fields(store: Store) {
    let runs = store.runs();
    let mut original = run("r", "w", RunStatus::Running, 0);
    original.state = object(json!({"keep": 1, "deep": {"a": 1}}));
    original.pause = full_run().pause;
    runs.create(&original).await.unwrap();
    runs.claim("r", "one", TTL, false).await.unwrap().unwrap();
    let fields = json!({
        "status": "failed", "state.error": "boom", "state.deep.b": 2, "dynamic.step.jobs": [1],
        "pause.resume_at": moment(9), "last_recovery_at": moment(8), "agent_url": null,
    });
    runs.patch("r", object(fields)).await.unwrap();
    let patched = runs.get("r").await.unwrap().unwrap();
    assert_eq!(patched.status, RunStatus::Failed);
    assert_eq!(Value::from(patched.state), json!({"keep": 1, "deep": {"a": 1, "b": 2}, "error": "boom"}));
    assert_eq!(Value::from(patched.dynamic), json!({"step": {"jobs": [1]}}));
    assert_eq!(patched.pause.unwrap().resume_at, moment(9));
    assert_eq!(patched.last_recovery_at, Some(moment(8)));
    assert_eq!((patched.epoch, patched.owner_id.as_deref()), (1, Some("one")));

    runs.patch("r", object(json!({"pause": null}))).await.unwrap();
    assert_eq!(runs.get("r").await.unwrap().unwrap().pause, None);
    assert!(matches!(runs.patch("r", object(json!({"epoch": 9}))).await, Err(Error::Invalid(_))));
    assert!(matches!(runs.patch("none", object(json!({"status": "failed"}))).await, Err(Error::NotFound(_))));
}

async fn workspaces_are_kept_apart_from_updates(store: Store) {
    let runs = store.runs();
    let run = run("r", "w", RunStatus::Running, 0);
    runs.create(&run).await.unwrap();
    let workspace = |runner: &str, dir: &str| RunnerWorkspace {
        step_id: "s".into(),
        runner_id: runner.into(),
        dir: dir.into(),
        recorded_at: moment(0),
    };
    for (runner, dir) in [("a", "/x"), ("a", "/y"), ("b", "/x"), ("a", "/x")] {
        runs.add_workspace("r", &workspace(runner, dir)).await.unwrap();
    }
    let changed = Run { status: RunStatus::WaitingAgent, ..run.clone() };
    runs.update_changed(&run, &changed).await.unwrap();
    let stored = runs.get("r").await.unwrap().unwrap().runner_workspaces;
    assert_eq!(stored, [workspace("a", "/x"), workspace("a", "/y"), workspace("b", "/x")]);
    runs.remove_workspaces("r", &[]).await.unwrap();
    runs.remove_workspaces("r", &[("a".into(), "/x".into()), ("b".into(), "/none".into())]).await.unwrap();
    let stored = runs.get("r").await.unwrap().unwrap().runner_workspaces;
    assert_eq!(stored, [workspace("a", "/y"), workspace("b", "/x")]);
}

async fn several_runs(store: &Store) {
    let job = Run { kind: RunKind::Job, parent_run_id: Some("a1".into()), ..run("job", "a", RunStatus::Running, 0) };
    for run in [
        run("a1", "a", RunStatus::Completed, 10),
        run("a2", "a", RunStatus::Failed, 20),
        run("a3", "a", RunStatus::Completed, 30),
        run("b1", "b", RunStatus::WaitingApproval, 5),
        run("c1", "c", RunStatus::Running, 40),
        job,
    ] {
        store.runs().create(&run).await.unwrap();
    }
}

async fn lists_filter_page_and_count(store: Store) {
    several_runs(&store).await;
    let all = RunFilter { limit: 50, ..RunFilter::default() };
    let some = |ids: &[&str]| Some(ids.iter().map(|id| (*id).to_owned()).collect());
    let cases: Vec<(RunFilter, &[&str], u64)> = vec![
        (all.clone(), &["b1", "a1", "a2", "a3", "c1"], 5),
        (RunFilter { limit: 0, ..all.clone() }, &["b1", "a1", "a2", "a3", "c1"], 5),
        (RunFilter { limit: 2, offset: 1, ..all.clone() }, &["a1", "a2"], 5),
        (RunFilter { offset: 9, ..all.clone() }, &[], 5),
        (RunFilter { include_jobs: true, limit: 1, ..all.clone() }, &["job"], 6),
        (RunFilter { workflow_ids: some(&["a", "c"]), ..all.clone() }, &["a1", "a2", "a3", "c1"], 4),
        (RunFilter { workflow_ids: some(&[]), ..all.clone() }, &[], 0),
        (RunFilter { exclude_workflow_ids: vec!["a".into()], ..all.clone() }, &["b1", "c1"], 2),
        (
            RunFilter { workflow_ids: some(&["a", "b"]), exclude_workflow_ids: vec!["a".into()], ..all.clone() },
            &["b1"],
            1,
        ),
        (RunFilter { statuses: vec![RunStatus::Failed, RunStatus::Running], ..all.clone() }, &["a2", "c1"], 2),
        (RunFilter { search: Some("REQUEST A".into()), ..all.clone() }, &["a1", "a2", "a3"], 3),
        (RunFilter { search: Some(String::new()), ..all.clone() }, &["b1", "a1", "a2", "a3", "c1"], 5),
        // Text, not a pattern: `.*` or an unbalanced bracket is nothing special.
        (RunFilter { search: Some("re.*".into()), ..all.clone() }, &[], 0),
        (RunFilter { search: Some("(".into()), ..all.clone() }, &[], 0),
        (RunFilter { parent_run_id: Some("a1".into()), include_jobs: true, ..all }, &["job"], 1),
    ];
    for (filter, expected, total) in cases {
        let (found, count) = store.runs().list(&filter).await.unwrap();
        assert_eq!((ids(&found).as_slice(), count), (expected, total), "{filter:?}");
    }
}

async fn lists_leave_out_heavy_fields(store: Store) {
    let runs = store.runs();
    let full = Run { kind: RunKind::Workflow, ..full_run() };
    runs.create(&full).await.unwrap();
    let (found, _) = runs.list(&RunFilter::default()).await.unwrap();
    let light = &found[0];
    let expected = Run {
        state: Object::new(),
        step_inputs: Object::new(),
        step_outputs: Object::new(),
        routing_log: vec![],
        trace_data: Object::new(),
        dynamic: Object::new(),
        updated_at: light.updated_at,
        ..full
    };
    assert_eq!(*light, expected);
}

async fn groups_count_by_status(store: Store) {
    several_runs(&store).await;
    let runs = store.runs();
    let (groups, total) = runs.groups(&RunFilter { limit: 10, ..RunFilter::default() }).await.unwrap();
    assert_eq!(total, 3);
    let shown: Vec<_> = groups.iter().map(|g| (g.workflow_id.as_str(), g.latest.id.as_str(), g.total)).collect();
    assert_eq!(shown, [("b", "b1", 1), ("a", "a1", 3), ("c", "c1", 1)]);
    assert_eq!(groups[1].counts, BTreeMap::from([(RunStatus::Completed, 2), (RunStatus::Failed, 1)]));

    let page = RunFilter { limit: 1, offset: 1, ..RunFilter::default() };
    let (groups, total) = runs.groups(&page).await.unwrap();
    assert_eq!((groups[0].workflow_id.as_str(), groups.len(), total), ("a", 1, 3));

    let visible = RunFilter { exclude_workflow_ids: vec!["a".into(), "b".into()], ..RunFilter::default() };
    let (groups, total) = runs.groups(&visible).await.unwrap();
    assert_eq!((groups[0].workflow_id.as_str(), groups.len(), total), ("c", 1, 1));

    let nothing = RunFilter { search: Some("nothing like it".into()), ..RunFilter::default() };
    let (groups, total) = runs.groups(&nothing).await.unwrap();
    assert!(groups.is_empty() && total == 0);
}

async fn runs_are_found_by_commit(store: Store) {
    let runs = store.runs();
    let on = |id: &str, workflow: &str, status, key: &str| Run {
        pr_head_dedup_key: Some(key.into()),
        ..run(id, workflow, status, 0)
    };
    runs.create(&on("done", "w", RunStatus::Completed, "o/r:1:a")).await.unwrap();
    runs.create(&on("ten", "w", RunStatus::Running, "o/r:10:a")).await.unwrap();
    runs.create(&on("other", "x", RunStatus::Running, "o/r:1:b")).await.unwrap();
    runs.create(&on("dot", "w", RunStatus::Running, "oxr:1:a")).await.unwrap();

    let found = runs.find_by_dedup_key("w", "o/r:1:a").await.unwrap();
    assert_eq!(found.unwrap().id, "done", "finished runs count: one run per commit, for ever");
    assert_eq!(runs.find_by_dedup_key("w", "o/r:1:b").await.unwrap(), None);
    assert_eq!(runs.find_active_by_dedup_prefix("w", "o/r:1:").await.unwrap(), None);
    assert_eq!(runs.find_active_by_dedup_prefix("w", "o.r:1:").await.unwrap(), None, "no pattern");
    assert_eq!(runs.find_active_by_dedup_prefix("x", "o/r:1:").await.unwrap().unwrap().id, "other");

    let earlier = Run { created_at: moment(-60), ..on("earlier", "w", RunStatus::Running, "o/r:1:0") };
    runs.create(&earlier).await.unwrap();
    let latest = runs.find_latest_by_dedup_prefix("w", "o/r:1:").await.unwrap();
    assert_eq!(latest.unwrap().id, "done", "the newest, finished or not");
    assert_eq!(runs.find_latest_by_dedup_prefix("w", "o.r:1:").await.unwrap(), None, "no pattern");
    assert_eq!(runs.find_latest_by_dedup_prefix("w", "o/r:2:").await.unwrap(), None);
}

async fn prune_keeps_the_newest_finished(store: Store) {
    let runs = store.runs();
    for (id, status, age) in [
        ("new", RunStatus::Completed, 1),
        ("newer", RunStatus::Failed, 0),
        ("waiting", RunStatus::WaitingApproval, 50),
        ("old", RunStatus::Cancelled, 10),
        ("older", RunStatus::Rejected, 20),
    ] {
        runs.create(&run(id, "w", status, age)).await.unwrap();
    }
    runs.create(&run("elsewhere", "x", RunStatus::Completed, 99)).await.unwrap();
    for (id, parent) in [("old-job", "old"), ("new-job", "new")] {
        let job =
            Run { kind: RunKind::Job, parent_run_id: Some(parent.into()), ..run(id, "w", RunStatus::Completed, 0) };
        runs.create(&job).await.unwrap();
    }
    let deleted: BTreeSet<_> = runs.prune("w", 2).await.unwrap().into_iter().collect();
    assert_eq!(deleted, BTreeSet::from(["old", "older", "old-job"].map(String::from)));
    let everything = RunFilter { include_jobs: true, ..RunFilter::default() };
    let (left, _) = runs.list(&everything).await.unwrap();
    let left: BTreeSet<_> = ids(&left).into_iter().collect();
    assert_eq!(left, BTreeSet::from(["new", "newer", "waiting", "elsewhere", "new-job"]));
    assert!(runs.prune("w", 2).await.unwrap().is_empty());
}

async fn only_an_ended_run_nobody_holds_is_deleted(store: Store) {
    let runs = store.runs();
    for status in RunStatus::INCOMPLETE {
        let id = format!("{status:?}");
        runs.create(&run(&id, "w", status, 0)).await.unwrap();
        assert!(runs.delete_ended(&id).await.unwrap().is_empty(), "{id}");
        assert!(runs.get(&id).await.unwrap().is_some(), "{id}");
    }
    let later = Utc::now() + chrono::TimeDelta::minutes(1);
    let held = Run { lease_expires_at: Some(later), ..run("held", "w", RunStatus::Failed, 0) };
    runs.create(&held).await.unwrap();
    assert!(runs.delete_ended("held").await.unwrap().is_empty());

    let released = Run { lease_expires_at: Some(moment(0)), ..run("done", "w", RunStatus::Completed, 0) };
    runs.create(&released).await.unwrap();
    let job =
        Run { kind: RunKind::Job, parent_run_id: Some("done".into()), ..run("job", "w", RunStatus::Completed, 0) };
    runs.create(&job).await.unwrap();
    // A run of its own, which only was started by it.
    let child = Run { parent_run_id: Some("done".into()), ..run("child", "w", RunStatus::Completed, 0) };
    runs.create(&child).await.unwrap();
    assert_eq!(runs.delete_ended("done").await.unwrap(), ["done", "job"]);
    assert!(runs.get("child").await.unwrap().is_some());
    assert!(runs.delete_ended("done").await.unwrap().is_empty());
    assert!(runs.delete_ended("nobody").await.unwrap().is_empty());
}
