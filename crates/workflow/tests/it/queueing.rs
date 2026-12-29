//! Workflows with a concurrency limit.

use std::time::Duration;

use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, Run, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::ports::{LeaseStore, MaintenanceJob, Repository, RunResumer, RunStore, StartRun};
use carrier_core::{json, Error, Object, Value};
use carrier_workflow::WaitingAgents;

use crate::support::{eventually, World};

const PATIENCE: Duration = Duration::from_secs(2);
const KEY: &str = "workflow:wf";

fn slow() -> Value {
    json!([{"id": "slow", "type": "work", "block": true}])
}

impl World {
    async fn limited(&self, limit: u32, steps: Value) {
        self.save(json!({ "id": "wf", "max_concurrency": limit, "steps": steps })).await;
    }

    /// Start a run that `slow` recognises by `name`.
    async fn go(&self, name: &str) -> String {
        let state = Object::from_iter([("name".to_owned(), json!(name))]);
        let request = StartRun { workflow_id: "wf".into(), state, ..StartRun::default() };
        self.runs.start_as(&Caller::System, request).await.unwrap().id
    }

    /// The runs that came to the step `slow`, in order.
    fn began(&self) -> Vec<String> {
        let log = self.script.log.lock().unwrap();
        log.iter().filter(|(step, _)| step == "slow").map(|(_, s)| s["name"].as_str().unwrap().to_owned()).collect()
    }

    async fn began_are(&self, names: &[&str]) {
        eventually(&format!("{names:?} began"), || async { self.began() == names }).await;
    }

    async fn note(&self, id: &str, step: &str) -> Value {
        self.get(id).await.state.get(&format!("_queue_wait_{step}")).cloned().unwrap_or_default()
    }

    async fn queued_at(&self, id: &str, step: &str, position: usize) {
        eventually("the run queues", || async { self.note(id, step).await["position"] == position }).await;
    }

    async fn holders(&self) -> Vec<String> {
        let (holders, _) = self.store.leases().inspect(KEY).await.unwrap();
        holders.into_iter().map(|lease| lease.holder).collect()
    }

    async fn waiters(&self) -> Vec<String> {
        let (_, queue) = self.store.leases().inspect(KEY).await.unwrap();
        queue.into_iter().map(|lease| lease.holder).collect()
    }

    async fn status_is(&self, id: &str, status: RunStatus) {
        eventually(&format!("the run is {status:?}"), || async { self.get(id).await.status == status }).await;
    }

    async fn set_limit(&self, limit: Option<u32>) {
        let workflows = self.store.repository::<WorkflowDefinition>();
        let mut workflow = workflows.get("wf").await.unwrap().unwrap();
        workflow.max_concurrency = limit;
        workflows.put(&workflow).await.unwrap();
    }
}

fn has_note(run: &Run) -> bool {
    run.state.keys().any(|key| key.starts_with("_queue_wait_"))
}

#[tokio::test]
async fn more_runs_than_the_limit_wait_in_the_order_they_came() {
    let world = World::new();
    world.limited(1, slow()).await;
    let first = world.go("1").await;
    world.began_are(&["1"]).await;
    let second = world.go("2").await;
    world.queued_at(&second, "slow", 1).await;
    let third = world.go("3").await;
    world.queued_at(&third, "slow", 2).await;

    let run = world.get(&second).await;
    let note = &run.state["_queue_wait_slow"];
    assert_eq!((run.status, run.step_statuses["slow"]), (RunStatus::Running, StepStatus::Pending));
    let expected = json!({"stage": "workflow", "key": KEY, "limit": 1, "position": 1, "holders": 1,
        "since": run.created_at, "agent_id": null});
    assert_eq!(*note, expected);
    let (holders, queue) = world.store.leases().inspect_detailed(KEY).await.unwrap();
    assert_eq!(json!(holders[0].details), json!({"run_id": first, "workflow_id": "wf"}));
    assert_eq!(json!(queue[1].details), json!({"run_id": third, "workflow_id": "wf"}));

    world.script.gate.add_permits(1);
    world.began_are(&["1", "2"]).await;
    world.script.gate.add_permits(2);
    world.runs.idle().await;
    assert_eq!(world.began(), ["1", "2", "3"]);
    for id in [&first, &second, &third] {
        let run = world.get(id).await;
        assert_eq!((run.status, has_note(&run)), (RunStatus::Completed, false));
    }
    assert!(world.store.leases().keys("workflow:").await.unwrap().is_empty());
}

#[tokio::test]
async fn as_many_runs_as_the_limit_allows_go_at_once() {
    let world = World::new();
    world.limited(2, slow()).await;
    world.go("1").await;
    world.go("2").await;
    eventually("two run", || async { world.began().len() == 2 }).await;
    let third = world.go("3").await;
    world.queued_at(&third, "slow", 1).await;
    assert_eq!(world.note(&third, "slow").await["holders"], 2);
    world.script.gate.add_permits(3);
    assert_eq!(world.settled(&third).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn a_workflow_without_a_limit_takes_no_slots() {
    let world = World::new();
    world.save(json!({ "id": "wf", "steps": slow() })).await;
    world.go("1").await;
    world.go("2").await;
    eventually("both run", || async { world.began().len() == 2 }).await;
    // Beyond a few heartbeats.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(world.store.leases().keys("workflow:").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_run_that_fails_makes_room() {
    let world = World::new();
    world.limited(1, json!([{"id": "slow", "type": "work", "fail": "broken"}])).await;
    let ids = [world.go("1").await, world.go("2").await, world.go("3").await];
    world.runs.idle().await;
    for id in &ids {
        assert_eq!(world.get(id).await.status, RunStatus::Failed);
    }
    assert!(world.holders().await.is_empty());
}

#[tokio::test]
async fn ending_a_run_gives_up_its_slot_or_its_place() {
    let world = World::new();
    world.limited(1, slow()).await;
    let holder = world.go("1").await;
    world.began_are(&["1"]).await;
    let ended = world.go("2").await;
    world.queued_at(&ended, "slow", 1).await;
    let deleted = world.go("3").await;
    world.queued_at(&deleted, "slow", 2).await;
    let last = world.go("4").await;
    world.queued_at(&last, "slow", 3).await;

    let run = world.runs.terminate(&Caller::System, &ended).await.unwrap();
    assert_eq!((run.status, has_note(&run)), (RunStatus::Failed, false));
    world.runs.delete(&Caller::System, &deleted).await.unwrap();
    world.queued_at(&last, "slow", 1).await;
    assert_eq!(world.waiters().await, std::slice::from_ref(&last));

    world.runs.terminate(&Caller::System, &holder).await.unwrap();
    world.began_are(&["1", "4"]).await;
    world.script.gate.add_permits(1);
    assert_eq!(world.settled(&last).await.status, RunStatus::Completed);

    // One that was ended while it waited can be retried.
    world.script.gate.add_permits(1);
    world.runs.retry(&Caller::System, &ended).await.unwrap();
    assert_eq!(world.settled(&ended).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn a_run_that_waits_for_a_person_makes_room_and_queues_again() {
    let world = World::new();
    let steps = json!([{"id": "ok", "type": "human_approval"}, {"id": "slow", "type": "work", "block": true}]);
    world.limited(1, steps).await;
    let first = world.go("1").await;
    world.status_is(&first, RunStatus::WaitingApproval).await;
    let second = world.go("2").await;
    world.status_is(&second, RunStatus::WaitingApproval).await;
    assert!(world.holders().await.is_empty());

    world.runs.approve(&Caller::System, &second, Decision::default()).await.unwrap();
    world.began_are(&["2"]).await;
    let shown = world.runs.approve(&Caller::System, &first, Decision::default()).await.unwrap();
    assert_eq!((shown.status, shown.step_statuses["ok"]), (RunStatus::Running, StepStatus::Running));
    world.queued_at(&first, "ok", 1).await;
    // The answer is in; there is nothing to decide any more.
    world.runs.approve(&Caller::System, &first, Decision::default()).await.unwrap_err();

    world.script.gate.add_permits(2);
    let run = world.settled(&first).await;
    assert_eq!((run.status, has_note(&run)), (RunStatus::Completed, false));
}

#[tokio::test]
async fn several_answers_are_taken_while_the_run_queues() {
    let world = World::new();
    let steps = json!([
        {"id": "fan", "type": "parallel", "targets": ["a", "b"]},
        {"id": "a", "type": "human_approval", "output_key": "a", "next": "both"},
        {"id": "b", "type": "human_approval", "output_key": "b", "next": "both"},
        {"id": "both", "type": "join"},
    ]);
    world.limited(1, steps).await;
    let id = world.go("1").await;
    world.status_is(&id, RunStatus::WaitingApproval).await;
    world.store.leases().acquire(KEY, "other", 1, PATIENCE * 100, chrono::Utc::now()).await.unwrap();
    for _ in 0..2 {
        world.runs.approve(&Caller::System, &id, Decision::default()).await.unwrap();
    }
    world.runs.approve(&Caller::System, &id, Decision::default()).await.unwrap_err();
    assert_eq!(world.get(&id).await.status, RunStatus::Running);
    world.store.leases().release(KEY, "other").await.unwrap();
    let run = world.settled(&id).await;
    assert_eq!((run.status, &run.state["a"], &run.state["b"]), (RunStatus::Completed, &json!(true), &json!(true)));
}

#[tokio::test]
async fn a_decision_for_a_step_counts_for_no_other() {
    let world = World::new();
    let steps = json!([
        {"id": "fan", "type": "parallel", "targets": ["a", "b"]},
        {"id": "a", "type": "human_approval", "output_key": "a", "next": "both"},
        {"id": "b", "type": "human_approval", "output_key": "b", "next": "both"},
        {"id": "both", "type": "join"},
    ]);
    world.limited(1, steps).await;
    let id = world.go("1").await;
    world.status_is(&id, RunStatus::WaitingApproval).await;
    world.store.leases().acquire(KEY, "other", 1, PATIENCE * 100, chrono::Utc::now()).await.unwrap();
    let next = async || world.runs.open_decision(&Caller::System, &world.get(&id).await).await.unwrap().unwrap().step;
    let decide = async |step: &str| {
        let yes = Decision { approved: true, ..Decision::default() };
        world.runs.decide_at(&Caller::System, &id, step, yes).await.map(drop)
    };
    let checked = next().await;
    assert_eq!(checked, "a");
    decide("a").await.unwrap();
    let again = Err(Error::Conflict("Step 'a' was already answered".into()));
    assert_eq!((decide(&checked).await, next().await.as_str()), (again.clone(), "b"));
    decide("b").await.unwrap();
    world.store.leases().release(KEY, "other").await.unwrap();
    assert_eq!(world.settled(&id).await.status, RunStatus::Completed);
    assert_eq!(decide("a").await, again);
}

#[tokio::test]
async fn a_run_keeps_its_slot_while_its_agent_works() {
    let world = World::new();
    world.limited(1, json!([{"id": "code", "type": "agent"}])).await;
    let first = world.go("1").await;
    world.status_is(&first, RunStatus::WaitingAgent).await;
    let second = world.go("2").await;
    world.queued_at(&second, "code", 1).await;
    world.runtime.alive.lock().unwrap().insert("http://code".into());
    WaitingAgents(world.runs.clone()).run(Object::new()).await.unwrap();
    let (holders, _) = world.store.leases().inspect(KEY).await.unwrap();
    let left = holders[0].expires_at - chrono::Utc::now();
    assert!(holders[0].holder == first && left.num_hours() >= 23, "{holders:?}");

    let output = || Resume::AgentOutput { output: Object::new() };
    world.runs.resume(&first, Some("code"), output()).await.unwrap();
    world.status_is(&first, RunStatus::Completed).await;
    world.status_is(&second, RunStatus::WaitingAgent).await;
    // A run that ended keeps nothing, whatever the job saw before.
    WaitingAgents(world.runs.clone()).run(Object::new()).await.unwrap();
    assert_eq!(world.holders().await, std::slice::from_ref(&second));
    world.runs.terminate(&Caller::System, &second).await.unwrap();
    assert!(world.holders().await.is_empty());
}

#[tokio::test]
async fn a_changed_limit_counts_for_runs_that_wait_or_execute() {
    let world = World::new();
    world.save(json!({ "id": "wf", "steps": slow() })).await;
    let first = world.go("1").await;
    world.began_are(&["1"]).await;
    world.set_limit(Some(1)).await;
    eventually("the run is counted", || async { world.holders().await == std::slice::from_ref(&first) }).await;
    let second = world.go("2").await;
    world.queued_at(&second, "slow", 1).await;
    world.set_limit(Some(2)).await;
    world.began_are(&["1", "2"]).await;
    let third = world.go("3").await;
    world.queued_at(&third, "slow", 1).await;
    world.set_limit(None).await;
    world.began_are(&["1", "2", "3"]).await;
    assert!(world.waiters().await.is_empty());
    world.script.gate.add_permits(3);
    let run = world.settled(&third).await;
    assert_eq!((run.status, has_note(&run)), (RunStatus::Completed, false));
}

#[tokio::test]
async fn a_restart_changes_neither_who_works_nor_who_is_next() {
    let world = World::new();
    world.limited(1, slow()).await;
    let first = world.go("1").await;
    world.began_are(&["1"]).await;
    let second = world.go("2").await;
    world.queued_at(&second, "slow", 1).await;
    let since = world.note(&second, "slow").await["since"].clone();
    let third = world.go("3").await;
    world.queued_at(&third, "slow", 2).await;
    world.runs.shutdown(PATIENCE).await;
    assert_eq!(world.get(&second).await.status, RunStatus::Running);

    // More often than a run that crashes its server may be taken over.
    let mut peer = world.peer("b");
    for name in ["c", "d", "e", "f", "g"] {
        assert_eq!(peer.runs.take_over_abandoned().await.unwrap().len(), 3);
        peer.began_are(&["1"]).await;
        peer.queued_at(&third, "slow", 2).await;
        assert_eq!(peer.note(&second, "slow").await["since"], since);
        assert_eq!(peer.holders().await, std::slice::from_ref(&first));
        peer.runs.shutdown(PATIENCE).await;
        peer = world.peer(name);
    }
    peer.runs.take_over_abandoned().await.unwrap();
    peer.script.gate.add_permits(3);
    peer.runs.idle().await;
    assert_eq!(peer.began(), ["1", "2", "3"]);
    for id in [&first, &second, &third] {
        let run = peer.get(id).await;
        assert_eq!((run.status, run.recovery_attempts, has_note(&run)), (RunStatus::Completed, 0, false));
    }
    assert!(peer.script.seen("slow").keys().all(|key| !key.starts_with("_queue_wait_")));
}

#[tokio::test]
async fn a_run_taken_away_while_it_queues_leaves_the_slot_to_its_new_owner() {
    let world = World::new();
    world.limited(1, slow()).await;
    world.go("1").await;
    world.began_are(&["1"]).await;
    let second = world.go("2").await;
    world.queued_at(&second, "slow", 1).await;
    world.store.runs().claim(&second, "elsewhere", Duration::from_secs(60), true).await.unwrap().unwrap();
    world.script.gate.add_permits(2);
    world.runs.idle().await;
    assert_eq!((world.began(), world.waiters().await), (vec!["1".to_owned()], vec![second]));
}

#[tokio::test]
async fn a_run_does_not_wait_for_the_run_that_started_it() {
    let world = World::new();
    world.limited(1, slow()).await;
    let parent = world.go("parent").await;
    world.began_are(&["parent"]).await;
    let child = |parent: &str, name: &str| StartRun {
        workflow_id: "wf".into(),
        parent_run_id: Some(parent.to_owned()),
        state: Object::from_iter([("name".to_owned(), json!(name))]),
        ..StartRun::default()
    };
    let between = StartRun { workflow_id: "other".into(), ..child(&parent, "between") };
    world.save(json!({ "id": "other", "steps": [{"id": "x", "type": "work"}] })).await;
    let between = world.runs.start_as(&Caller::System, between).await.unwrap().id;
    world.runs.start_as(&Caller::System, child(&between, "child")).await.unwrap();
    world.began_are(&["parent", "child"]).await;
    let stranger = world.go("stranger").await;
    world.queued_at(&stranger, "slow", 1).await;
    // One that waits itself passes nothing on.
    let late = world.runs.start_as(&Caller::System, child(&stranger, "late")).await.unwrap().id;
    world.queued_at(&late, "slow", 2).await;
    world.script.gate.add_permits(4);
    assert_eq!(world.settled(&late).await.status, RunStatus::Completed);
}
