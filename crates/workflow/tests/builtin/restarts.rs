//! A process goes away and another one, on the same database, continues.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, Run, RunStatus, StepStatus};
use carrier_core::{json, Object, Value};
use carrier_graph::Checkpointer;
use carrier_workflow::outputs::{Origin, OutputLimits, StepOutputs};

use crate::chaos::faults::{Journal, Life};
use crate::database::{on_each_database, Database};
use crate::world::{Ground, Process, World};

on_each_database!(
    a_paused_run_is_approved_in_the_next_process,
    a_killed_process_loses_only_the_step_it_was_in,
    a_run_that_paused_while_a_peer_looked_for_it_is_not_executed_as_paused,
    every_approval_stays_in_the_history,
    approvals_given_at_the_same_time_all_stay_in_the_history,
    approvals_an_earlier_version_stored_stay_in_the_history,
);

fn definition() -> Value {
    json!({"steps": [
        {"id": "plan", "type": "python", "code": "output = 1"},
        {"id": "fan", "type": "parallel", "targets": ["left", "right"]},
        {"id": "left", "type": "python", "code": "output = 1", "next": "both"},
        {"id": "right", "type": "python", "code": "output = 1", "next": "both"},
        {"id": "both", "type": "join"},
        {"id": "ok", "type": "human_approval", "output_key": "ok",
         "routes": [{"when": "ok", "next": "ship"}, {"next": "END"}]},
        {"id": "ship", "type": "python", "code": "output = 1"},
    ]})
}

fn ground(database: Database) -> Ground {
    let ground = Ground::new(database);
    // Too large to stay in state, so the next process reads it from storage.
    ground.outside.script("plan", |_, _| json!("p".repeat(1000)));
    ground.outside.script("left", |state, _| json!(state["plan"].as_str().unwrap().len()));
    ground.outside.script("right", |_, _| json!("r"));
    ground
        .outside
        .script("ship", |state, _| json!([state["plan"].as_str().unwrap().len(), state["left"], state["right"]]));
    ground
}

async fn a_paused_run_is_approved_in_the_next_process(database: Database) {
    let ground = ground(database);
    let first = World::on(ground.clone(), "first").await;
    let id = first.begin(definition(), json!({})).await;
    assert_eq!(first.settled(&id).await.status, RunStatus::WaitingApproval);
    drop(first);

    let next = World::on(ground, "next").await;
    assert!(next.runs.take_over_abandoned().await.unwrap().is_empty(), "nobody has to hold a paused run");
    next.runs.approve(&Caller::System, &id, Decision::default()).await.unwrap();
    let run = next.settled(&id).await;
    assert_eq!((run.status, &run.state["ship"]), (RunStatus::Completed, &json!([1000, 1000, "r"])));
    let mut ran = next.outside().ran();
    ran.sort_unstable();
    assert_eq!(ran, ["left", "plan", "right", "ship"]);
}

async fn a_killed_process_loses_only_the_step_it_was_in(database: Database) {
    let ground = ground(database);
    ground.outside.stuck.lock().unwrap().insert("right".into());
    // Its own runtime, so that everything it does stops at once.
    let process = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let within = ground.clone();
    let started = process.spawn(async move {
        let world = World::on(within, "first").await;
        let id = world.begin(definition(), json!({})).await;
        (world, id)
    });
    let (first, id) = started.await.unwrap();
    let next = World::on(ground.clone(), "next").await;
    let mut saved = false;
    for _ in 0..400 {
        let run = next.get(&id).await;
        saved = run.step_statuses["left"] == StepStatus::Finished && ground.outside.times("right") == 1;
        if saved {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(saved, "the first process did not get to the step it is killed in");
    drop(first);
    // Waits for its threads, so that it cannot act any more from here on.
    tokio::task::spawn_blocking(move || process.shutdown_timeout(Duration::from_secs(10))).await.unwrap();
    ground.outside.stuck.lock().unwrap().clear();

    // What happens by itself once the lease has run out.
    let run = next.get(&id).await;
    assert_eq!(run.status, RunStatus::Running);
    // It may have had the time to let go of the run itself.
    if let Some(owner) = &run.owner_id {
        assert_eq!(owner, "first");
        next.store.runs().release(&id, owner, run.epoch, true).await.unwrap();
    }
    assert_eq!(next.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&id));
    let run = next.settled(&id).await;
    assert_eq!(run.status, RunStatus::WaitingApproval, "{:?} {:?}", run.state.get("error"), run.step_statuses);
    next.runs.approve(&Caller::System, &id, Decision::default()).await.unwrap();
    let run = next.settled(&id).await;
    assert_eq!((run.status, &run.state["ship"]), (RunStatus::Completed, &json!([1000, 1000, "r"])));
    let times = ["plan", "left", "right", "ship"].map(|step| ground.outside.times(step));
    assert_eq!(times, [1, 1, 2, 1]);
}

/// Shown as paused while it executes, a run is lost with its next process:
/// nobody looks for a paused run that has been let go.
async fn a_run_that_paused_while_a_peer_looked_for_it_is_not_executed_as_paused(database: Database) {
    let ground = ground(database);
    let first = World::on(ground.clone(), "first").await;
    let id = first.begin(definition(), json!({})).await;
    let paused = first.settled(&id).await;
    assert_eq!(paused.status, RunStatus::WaitingApproval);
    // The process is gone. Somebody left an answer, but did not wake the run.
    first.store.runs().claim(&id, "first", Duration::ZERO, true).await.unwrap().unwrap();
    let yes = Resume::Decision(Decision { approved: true, ..Decision::default() }).into_value();
    first.store.key_values().set(&format!("run_mail:{id}"), "ok", yes, None).await.unwrap();
    drop(first);
    tokio::time::sleep(Duration::from_millis(2)).await;

    let journal = Arc::new(Journal::default());
    let life = Life::new("next", 0, Arc::clone(&journal));
    // The peer saw the run before it paused.
    *life.read_before.lock().unwrap() = Some(vec![Run { status: RunStatus::Running, ..paused }]);
    let process = Process { storage: Box::new(move |ports| life.between(ports)), ..Process::new("next") };
    let next = World::start_process(ground, process).await;
    assert_eq!(next.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&id));
    assert_eq!(next.settled(&id).await.status, RunStatus::Completed);
    let shown = journal.statuses.lock().unwrap().clone();
    let went = [(RunStatus::WaitingApproval, RunStatus::Running), (RunStatus::Running, RunStatus::Completed)];
    assert_eq!(shown, went.map(|(from, to)| (id.clone(), from, to)));
}

fn approvers(run: &Run) -> Vec<&str> {
    let mut names: Vec<_> = run.state["approval_history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["approver_name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

fn by(name: &str) -> Decision {
    Decision { approved: true, approver_name: Some(name.into()), ..Decision::default() }
}

/// Together the entries are larger than what other outputs keep in state.
async fn every_approval_stays_in_the_history(database: Database) {
    let world = World::new(database).await;
    let steps: Vec<Value> = (1..=5).map(|n| json!({"id": format!("ok{n}"), "type": "human_approval"})).collect();
    let id = world.run(json!(steps)).await.id;
    for name in ["Ann", "Bob", "Cid", "Dee", "Eve"] {
        world.runs.approve(&Caller::System, &id, by(name)).await.unwrap();
        world.settled(&id).await;
    }
    let run = world.get(&id).await;
    assert_eq!((run.status, approvers(&run)), (RunStatus::Completed, vec!["Ann", "Bob", "Cid", "Dee", "Eve"]));
}

async fn approvals_given_at_the_same_time_all_stay_in_the_history(database: Database) {
    let world = World::new(database).await;
    let steps = json!([
        {"id": "fan", "type": "parallel", "targets": ["a", "b", "c"]},
        {"id": "a", "type": "human_approval", "output_key": "a", "next": "all"},
        {"id": "b", "type": "human_approval", "output_key": "b", "next": "all"},
        {"id": "c", "type": "human_approval", "output_key": "c", "next": "all"},
        {"id": "all", "type": "join"},
    ]);
    for _ in 0..10 {
        let id = world.run(steps.clone()).await.id;
        let decide = |step, name| world.runs.decide_at(&Caller::System, &id, step, by(name));
        let (a, b, c) = tokio::join!(decide("a", "Ann"), decide("b", "Bob"), decide("c", "Cid"));
        (a.unwrap(), b.unwrap(), c.unwrap());
        let run = world.settled(&id).await;
        assert_eq!((run.status, approvers(&run)), (RunStatus::Completed, vec!["Ann", "Bob", "Cid"]));
    }
}

/// It kept a longer history as a reference to a file, like any output.
async fn approvals_an_earlier_version_stored_stay_in_the_history(database: Database) {
    let world = World::new(database).await;
    let steps: Vec<Value> = (1..=2).map(|n| json!({"id": format!("ok{n}"), "type": "human_approval"})).collect();
    let id = world.run(json!(steps)).await.id;
    let entries = json!([{"approver_name": "Old", "reason": "r".repeat(300)}, {"approver_name": "Older"}]);
    let outputs = StepOutputs::new(Arc::new(world.ground.blobs.clone()), OutputLimits::default());
    let origin = Origin { run_id: &id, step_id: "before", step_type: "human_approval", visit: 1 };
    let mut stored = outputs.offload(origin, Object::from_iter([("history".to_owned(), entries)])).await.unwrap();
    assert_eq!(stored["history"]["__ref__"], true);
    let mut checkpoint = world.store.checkpointer().load(&id).await.unwrap().unwrap();
    checkpoint.seq += 1;
    checkpoint.state.insert("approval_history".into(), stored.shift_remove("history").unwrap());
    world.store.checkpointer().commit(&checkpoint).await.unwrap();

    for name in ["Ann", "Bob"] {
        world.runs.approve(&Caller::System, &id, by(name)).await.unwrap();
        world.settled(&id).await;
    }
    let run = world.get(&id).await;
    assert_eq!((run.status, approvers(&run)), (RunStatus::Completed, vec!["Ann", "Bob", "Old", "Older"]));
}
