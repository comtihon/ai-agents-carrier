use std::sync::Arc;
use std::time::Duration;

use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, Run, RunKind, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::ports::{MaintenanceJob, Repository, RunStore};
use carrier_core::{json, Object, Value};
use carrier_store::memory::MemoryBlobStore;
use carrier_store::MemoryStore;
use carrier_workflow::{OrphanJobs, WaitingAgents};
use chrono::{TimeDelta, Utc};

use crate::support::{eventually, World};

const PATIENCE: Duration = Duration::from_secs(2);

fn chain() -> Value {
    json!([
        {"id": "a", "type": "work", "set": {"x": 1}},
        {"id": "slow", "type": "work", "block": true},
        {"id": "c", "type": "work"},
    ])
}

/// A run as the previous implementation left it: a document, no checkpoint.
fn legacy(steps: Value, status: RunStatus, done: &[&str]) -> Run {
    let mut run = Run::new("legacy", "wf", "please");
    run.status = status;
    for step in steps.as_array().unwrap() {
        let id = step["id"].as_str().unwrap();
        let finished = done.contains(&id);
        run.step_statuses.insert(id.into(), if finished { StepStatus::Finished } else { StepStatus::Pending });
        if finished {
            run.step_outputs.insert(id.into(), json!({ format!("out_{id}"): id, "_visit_counts": {id: 1} }));
        }
    }
    run.workflow_definition = Some(json!({"id": "wf", "steps": steps}));
    run.state = Object::from_iter([("_conv".to_owned(), json!("c-1")), ("noise".to_owned(), json!(1))]);
    run
}

#[tokio::test]
async fn shutdown_hands_runs_over_and_a_peer_continues_them() {
    let world = World::new();
    let id = world.start(chain()).await;
    eventually("the step runs", || async { world.script.count("slow") == 1 }).await;
    world.runs.shutdown(PATIENCE).await;
    assert_eq!(world.get(&id).await.status, RunStatus::Running);

    let peer = world.peer("b");
    assert_eq!(peer.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&id));
    peer.script.gate.add_permits(1);
    let run = peer.settled(&id).await;
    assert_eq!((run.status, &run.state["x"], run.recovery_attempts), (RunStatus::Completed, &json!(1), 0));
    assert_eq!([peer.script.count("a"), peer.script.count("slow"), peer.script.count("c")], [0, 1, 1]);
    assert!(run.step_statuses.values().all(|s| *s == StepStatus::Finished));
}

#[tokio::test]
async fn a_run_of_a_live_replica_is_left_alone() {
    let world = World::new();
    let id = world.start(chain()).await;
    eventually("the step runs", || async { world.script.count("slow") == 1 }).await;
    assert!(world.peer("b").runs.take_over_abandoned().await.unwrap().is_empty());
    assert!(world.runs.take_over_abandoned().await.unwrap().is_empty());
    world.script.gate.add_permits(1);
    assert_eq!(world.settled(&id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn an_executor_that_lost_its_run_writes_nothing_more() {
    let world = World::new();
    let id = world.start(chain()).await;
    eventually("the step runs", || async { world.script.count("slow") == 1 }).await;
    let claimed = world.store.runs().claim(&id, "b", Duration::from_secs(60), true).await.unwrap().unwrap();
    world.script.gate.add_permits(1);
    let run = world.settled(&id).await;
    assert_eq!((run.status, run.owner_id.as_deref(), run.epoch), (RunStatus::Running, Some("b"), claimed.epoch));
    assert_eq!((run.step_statuses["c"], world.script.count("c")), (StepStatus::Pending, 0));
}

#[tokio::test]
async fn a_paused_run_survives_a_restart_and_so_does_the_rejection() {
    let world = World::new();
    let steps = json!([
        {"id": "ok", "type": "human_approval", "routes": [{"when": "ok", "next": "yes"}, {"next": "slow"}]},
        {"id": "yes", "type": "work", "next": "END"},
        {"id": "slow", "type": "work", "block": true, "next": "END"},
    ]);
    let id = world.start(steps).await;
    world.settled(&id).await;
    let second = world.peer("b");
    second.runs.reject(&Caller::System, &id, Decision::default()).await.unwrap();
    eventually("the step runs", || async { second.script.count("slow") == 1 }).await;
    second.runs.shutdown(PATIENCE).await;
    let third = world.peer("c");
    third.runs.take_over_abandoned().await.unwrap();
    third.script.gate.add_permits(1);
    assert_eq!(third.settled(&id).await.status, RunStatus::Rejected);
}

/// Take the run over and die on it, `times` times.
async fn crash(store: &MemoryStore, id: &str, times: u32) {
    for attempt in 0..times {
        let owner = format!("crashed-{attempt}");
        let run = store.runs().claim(id, &owner, Duration::ZERO, true).await.unwrap().unwrap();
        store.runs().count_recovery(id).await.unwrap();
        store.runs().release(id, &owner, run.epoch, true).await.unwrap();
    }
}

#[tokio::test]
async fn a_run_that_keeps_crashing_its_server_is_given_up() {
    let world = World::new();
    let workflow = world.save(json!({"id": "wf", "steps": chain()})).await;
    let mut run = legacy(chain(), RunStatus::Running, &["a"]);
    run.current_step = Some("slow".into());
    world.store_run(&run).await;
    crash(&world.store, "legacy", 3).await;
    assert!(world.runs.take_over_abandoned().await.unwrap().is_empty());
    let run = world.settled("legacy").await;
    let error = "auto-failed: crashed the server on 3 consecutive recoveries (workflow 'wf' disabled to prevent a \
                 restart loop)";
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!(error)));
    let stored = world.store.repository::<WorkflowDefinition>().get(&workflow.id).await.unwrap().unwrap();
    assert!(!stored.enabled);
    assert!(world.script.visits().is_empty());
}

#[tokio::test]
async fn the_crash_guard_can_be_switched_off_and_progress_resets_it() {
    let world = World::on(MemoryStore::new(), MemoryBlobStore::default(), "a", 0);
    let mut run = legacy(chain(), RunStatus::Running, &["a"]);
    run.current_step = Some("slow".into());
    world.store_run(&run).await;
    crash(&world.store, "legacy", 7).await;
    assert_eq!(world.runs.take_over_abandoned().await.unwrap(), ["legacy"]);
    assert_eq!(world.get("legacy").await.recovery_attempts, 8);
    world.script.gate.add_permits(1);
    let run = world.settled("legacy").await;
    assert_eq!((run.status, run.recovery_attempts), (RunStatus::Completed, 0));
}

#[tokio::test]
async fn a_run_created_but_never_started_is_started() {
    let world = World::new();
    let mut run = legacy(json!([{"id": "a", "type": "work"}]), RunStatus::Running, &[]);
    run.state =
        Object::from_iter([("request".to_owned(), json!("please")), ("trigger_payload".to_owned(), json!({"n": 1}))]);
    world.store_run(&run).await;
    crash(&world.store, "legacy", 1).await;
    world.runs.take_over_abandoned().await.unwrap();
    let run = world.settled("legacy").await;
    assert_eq!((run.status, &run.state["trigger_payload"]), (RunStatus::Completed, &json!({"n": 1})));
}

#[tokio::test]
async fn an_approval_of_a_run_without_checkpoint_is_delivered() {
    let steps =
        json!([{"id": "a", "type": "work"}, {"id": "ok", "type": "human_approval"}, {"id": "c", "type": "work"}]);
    let world = World::new();
    let mut run = legacy(steps, RunStatus::WaitingApproval, &["a"]);
    run.current_step = Some("ok".into());
    run.step_statuses.insert("ok".into(), StepStatus::WaitingApproval);
    run.step_outputs.insert("__interrupt__".into(), json!([{"value": {"plan": "old"}}]));
    world.store_run(&run).await;
    world.runs.approve(&Caller::System, "legacy", Decision::default()).await.unwrap();
    let run = world.settled("legacy").await;
    assert_eq!((run.status, &run.state["ok"]), (RunStatus::Completed, &json!(true)));
    assert_eq!([world.script.count("a"), world.script.count("ok"), world.script.count("c")], [0, 1, 1]);
    let seen = world.script.seen("c");
    assert_eq!((&seen["request"], &seen["out_a"], &seen["_conv"]), (&json!("please"), &json!("a"), &json!("c-1")));
    assert!(!seen.contains_key("_visit_counts"));
}

/// The routing journal as the previous implementation wrote it: a step that
/// started, or `(from, to)` for a chosen route.
fn journal(run: &mut Run, entries: &[(&str, &str)]) {
    let entry = |(node, target): &(&str, &str)| {
        let event = if target.is_empty() { "node_start" } else { "route" };
        json!({"ts": "2026-01-01T00:00:00Z", "event": event, "node": node, "target": target, "iteration": 0})
    };
    run.routing_log = entries.iter().map(entry).collect();
}

fn branches() -> Value {
    json!([
        {"id": "fan", "type": "parallel", "targets": ["a", "ok", "ok2"]},
        {"id": "a", "type": "work", "next": "a2"},
        {"id": "a2", "type": "work", "next": "j"},
        {"id": "ok", "type": "human_approval", "next": "j"},
        {"id": "ok2", "type": "human_approval", "next": "j"},
        {"id": "j", "type": "join"},
        {"id": "tail", "type": "work"},
    ])
}

#[tokio::test]
async fn every_branch_of_a_run_without_checkpoint_goes_on() {
    let world = World::new();
    let mut run = legacy(branches(), RunStatus::WaitingApproval, &["fan", "a"]);
    run.current_step = Some("ok".into());
    for waiting in ["ok", "ok2"] {
        run.step_statuses.insert(waiting.into(), StepStatus::Running);
    }
    run.step_outputs.insert("__interrupt__".into(), json!([{"value": {"plan": "old"}}]));
    journal(&mut run, &[("fan", ""), ("a", ""), ("ok", ""), ("ok2", "")]);
    world.store_run(&run).await;
    world.runs.approve(&Caller::System, "legacy", Decision::default()).await.unwrap();
    let paused = world.settled("legacy").await;
    assert_eq!((paused.status, paused.current_step.as_deref()), (RunStatus::WaitingApproval, Some("ok2")));
    assert_eq!([world.script.count("a"), world.script.count("a2"), world.script.count("tail")], [0, 1, 0]);
    world.runs.approve(&Caller::System, "legacy", Decision::default()).await.unwrap();
    assert_eq!(world.settled("legacy").await.status, RunStatus::Completed);
    assert_eq!([world.script.count("a2"), world.script.count("tail")], [1, 1]);
}

#[tokio::test]
async fn a_running_run_without_checkpoint_joins_its_branches_and_keeps_to_its_route() {
    let steps = json!([
        {"id": "s", "type": "switch", "routes": [{"when": "never", "next": "other"}, {"next": "fan"}]},
        {"id": "other", "type": "work", "next": "tail"},
        {"id": "fan", "type": "parallel", "targets": ["a", "b"]},
        {"id": "a", "type": "work", "next": "j"},
        {"id": "b", "type": "work", "next": "j"},
        {"id": "j", "type": "join"},
        {"id": "tail", "type": "work"},
    ]);
    let world = World::new();
    let mut run = legacy(steps.clone(), RunStatus::Running, &["s", "fan", "a"]);
    run.step_statuses.insert("b".into(), StepStatus::Running);
    let begun = [("s", ""), ("s", "fan"), ("fan", ""), ("a", ""), ("b", "")];
    journal(&mut run, &begun);
    world.store_run(&run).await;
    crash(&world.store, "legacy", 1).await;
    world.runs.take_over_abandoned().await.unwrap();
    assert_eq!(world.settled("legacy").await.status, RunStatus::Completed);
    let counts = ["other", "a", "b", "tail"].map(|step| world.script.count(step));
    assert_eq!(counts, [0, 0, 1, 1]);
    assert!(world.script.seen("tail").contains_key("out_a"));

    // Everything on its way was done, only the final status is missing.
    let world = World::new();
    let mut run = legacy(steps, RunStatus::Running, &["s", "fan", "a", "b", "j", "tail"]);
    journal(&mut run, &[&begun[..], &[("j", ""), ("tail", "")]].concat());
    world.store_run(&run).await;
    crash(&world.store, "legacy", 1).await;
    world.runs.take_over_abandoned().await.unwrap();
    assert_eq!(world.settled("legacy").await.status, RunStatus::Completed);
    assert_eq!(["other", "tail"].map(|step| world.script.count(step)), [0, 0]);
}

#[tokio::test]
async fn a_loop_of_a_run_without_checkpoint_knows_its_earlier_rounds() {
    let steps = json!([
        {"id": "w", "type": "work"},
        {"id": "ok", "type": "human_approval"},
        {"id": "r", "type": "switch", "routes": [{"when": "len(approval_history) < 1", "next": "w"}, {"next": "e"}]},
        {"id": "e", "type": "work"},
    ]);
    let world = World::new();
    let mut run = legacy(steps, RunStatus::WaitingApproval, &["w", "r"]);
    run.current_step = Some("ok".into());
    run.step_statuses.insert("ok".into(), StepStatus::Running);
    run.state.insert("approval_history".into(), json!([{"step_id": "ok", "approved": true}]));
    journal(&mut run, &[("w", ""), ("ok", ""), ("r", ""), ("r", "w"), ("w", ""), ("ok", "")]);
    world.store_run(&run).await;
    world.runs.approve(&Caller::System, "legacy", Decision::default()).await.unwrap();
    assert_eq!(world.settled("legacy").await.status, RunStatus::Completed);
    assert_eq!(["w", "e"].map(|step| world.script.count(step)), [0, 1]);
}

#[tokio::test]
async fn a_failed_run_without_checkpoint_can_be_retried_and_restarted() {
    let steps = json!([{"id": "a", "type": "work"}, {"id": "b", "type": "work"}, {"id": "c", "type": "work"}]);
    let world = World::new();
    let mut run = legacy(steps.clone(), RunStatus::Failed, &["a"]);
    run.step_statuses.insert("b".into(), StepStatus::Failed);
    world.store_run(&run).await;
    world.runs.retry(&Caller::System, "legacy").await.unwrap();
    assert_eq!(world.settled("legacy").await.status, RunStatus::Completed);
    assert_eq!([world.script.count("a"), world.script.count("b"), world.script.count("c")], [0, 1, 1]);
    assert_eq!(world.script.seen("b")["out_a"], "a");

    let world = World::new();
    world.store_run(&legacy(steps, RunStatus::Completed, &["a", "b", "c"])).await;
    world.runs.restart_from(&Caller::System, "legacy", "b").await.unwrap();
    assert_eq!(world.settled("legacy").await.status, RunStatus::Completed);
    let seen = world.script.seen("b");
    assert!(seen.contains_key("out_a") && !seen.contains_key("out_b") && !seen.contains_key("out_c"));
}

#[tokio::test]
async fn a_silent_agent_fails_its_run_on_the_second_check() {
    let world = World::new();
    let run = world.run(json!([{"id": "code", "type": "agent"}])).await;
    let job = WaitingAgents(world.runs.clone());
    world.runtime.alive.lock().unwrap().insert("http://code".into());
    assert_eq!(job.run(Object::new()).await.unwrap(), json!({"checked": 1, "failed": []}));
    world.runtime.alive.lock().unwrap().clear();
    assert_eq!(job.run(Object::new()).await.unwrap(), json!({"checked": 1, "failed": []}));
    assert_eq!(job.run(Object::new()).await.unwrap(), json!({"checked": 1, "failed": [run.id]}));
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("Agent pod health check failed")));
}

#[tokio::test]
async fn jobs_of_a_finished_run_are_closed() {
    let world = World::new();
    let paused = world.run(json!([{"id": "ok", "type": "human_approval"}])).await;
    let ended = world.run(json!([{"id": "a", "type": "work"}])).await;
    for (id, parent) in [("live", &paused.id), ("orphan", &ended.id)] {
        let mut job = Run::new(id, "wf", "job");
        job.kind = RunKind::Job;
        job.parent_run_id = Some(parent.clone());
        job.updated_at = Utc::now() - TimeDelta::hours(1);
        world.store_run(&job).await;
    }
    assert!(world.runs.take_over_abandoned().await.unwrap().is_empty());
    let job: Arc<dyn MaintenanceJob> = Arc::new(OrphanJobs(world.runs.clone()));
    assert_eq!(job.run(Object::new()).await.unwrap(), json!({"closed": ["orphan"]}));
    assert_eq!(world.get("orphan").await.status, RunStatus::Cancelled);
    assert_eq!(world.get("live").await.status, RunStatus::Running);
}

/// The run of a dynamic step whose process died, with its job runs.
async fn abandoned_parent(world: &World, status: &str) -> Run {
    let mut run = legacy(chain(), RunStatus::Running, &["a"]);
    run.current_step = Some("slow".into());
    run.step_statuses.insert("slow".into(), StepStatus::Running);
    let attempt = |id: &str, status: &str| json!({"n": 1, "child_run_id": id, "status": status});
    let record = json!({
        "step_id": "slow", "status": status,
        "jobs": [
            {"id": "one", "attempts": [attempt("asked", "needs_input"), attempt("working", "running")]},
            {"id": "two", "attempts": []},
        ],
    });
    run.dynamic = Object::from_iter([("slow".to_owned(), record), ("gone".to_owned(), Value::Null)]);
    world.store_run(&run).await;
    for (id, status) in [
        ("working", RunStatus::Running),
        ("asked", RunStatus::WaitingApproval),
        ("orphan", RunStatus::Running),
        ("finished", RunStatus::Completed),
    ] {
        let parent_run_id = Some(run.id.clone());
        let job = Run { kind: RunKind::Job, status, parent_run_id, ..Run::new(id, "wf", "job") };
        world.store_run(&job).await;
    }
    crash(&world.store, &run.id, 1).await;
    run
}

async fn job_statuses(world: &World) -> [RunStatus; 4] {
    let mut statuses = [RunStatus::Failed; 4];
    for (status, id) in statuses.iter_mut().zip(["working", "asked", "orphan", "finished"]) {
        *status = world.get(id).await.status;
    }
    statuses
}

#[tokio::test]
async fn a_takeover_closes_only_jobs_no_live_plan_lists() {
    use RunStatus::{Cancelled, Completed, Running, WaitingApproval};
    for (record, expected, closed) in [
        ("running", [Running, WaitingApproval, Cancelled, Completed], vec!["orphan"]),
        ("completed", [Cancelled, Cancelled, Cancelled, Completed], vec!["asked", "orphan", "working"]),
    ] {
        let world = World::new();
        let run = abandoned_parent(&world, record).await;
        assert_eq!(world.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&run.id));
        assert_eq!(job_statuses(&world).await, expected, "{record}");
        // Closed ones are cleaned up after like any run that ended.
        let mut told: Vec<_> = world.listener.ended.lock().unwrap().iter().map(|(id, _)| id.clone()).collect();
        told.sort_unstable();
        assert_eq!(told, closed, "{record}");
        assert!(closed.iter().all(|id| world.runtime.cleaned.lock().unwrap().iter().any(|c| c == id)));

        // The end of the run leaves none behind.
        world.runs.terminate(&Caller::System, &run.id).await.unwrap();
        assert_eq!(job_statuses(&world).await, [Cancelled, Cancelled, Cancelled, Completed], "{record}");
        let ended = world.listener.ended.lock().unwrap().iter().filter(|(id, _)| id == "working").count();
        assert_eq!(ended, 1);
    }
}

#[tokio::test]
async fn failing_and_deleting_a_run_close_its_planned_jobs() {
    use RunStatus::{Cancelled, Completed};
    let world = World::new();
    let run = abandoned_parent(&world, "running").await;
    crash(&world.store, &run.id, 2).await;
    world.save(json!({"id": "wf", "steps": chain()})).await;
    assert!(world.runs.take_over_abandoned().await.unwrap().is_empty());
    assert_eq!(world.get(&run.id).await.status, RunStatus::Failed);
    assert_eq!(job_statuses(&world).await, [Cancelled, Cancelled, Cancelled, Completed]);

    let world = World::new();
    let run = abandoned_parent(&world, "running").await;
    world.runs.delete(&Caller::System, &run.id).await.unwrap();
    assert_eq!(job_statuses(&world).await, [Cancelled, Cancelled, Cancelled, Completed]);
}
