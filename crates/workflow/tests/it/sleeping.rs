//! Runs with a step that asked to be run again later.

use std::time::Duration;

use carrier_core::model::{Caller, RunStatus, StepStatus};
use carrier_core::ports::RunStore;
use carrier_core::{json, Value};
use carrier_graph::Checkpointer;
use carrier_store::memory::MemoryBlobStore;
use carrier_store::MemoryStore;

use crate::support::{eventually, World};

fn polling(looks: u32, pause_ms: u32) -> Value {
    json!([
        {"id": "wait", "type": "poll", "looks": looks, "pause_ms": pause_ms},
        {"id": "after", "type": "work"},
    ])
}

const HOUR: u32 = 3_600_000;

/// Start a run and let its step fall asleep.
async fn asleep(world: &World, steps: Value) -> String {
    let id = world.start(steps).await;
    eventually("the step sleeps", || async { world.get(&id).await.state.contains_key("wait") }).await;
    id
}

#[tokio::test]
async fn clients_see_one_running_step() {
    let world = World::new();
    let run = world.run(polling(4, 5)).await;
    assert_eq!((run.status, &run.state["wait"]), (RunStatus::Completed, &json!(4)));
    let log: Vec<_> = run.routing_log.iter().map(|e| (e["event"].clone(), e["node"].clone())).collect();
    let starts = log.iter().filter(|(event, _)| event == "node_start").count();
    assert_eq!(starts, 2, "{log:?}");

    let id = asleep(&world, polling(2, HOUR)).await;
    let run = world.get(&id).await;
    assert_eq!((run.status, run.current_step.as_deref()), (RunStatus::Running, Some("wait")));
    assert_eq!(run.step_statuses["wait"], StepStatus::Running);
    assert!(run.waiting_transition.is_none());
}

#[tokio::test]
async fn the_lease_is_kept_while_the_only_step_sleeps() {
    let world = World::new();
    let id = asleep(&world, polling(2, HOUR)).await;
    let before = world.get(&id).await.lease_expires_at.unwrap();
    eventually("the lease is renewed", || async { world.get(&id).await.lease_expires_at.unwrap() > before }).await;
    assert!(world.peer("b").runs.take_over_abandoned().await.unwrap().is_empty());
    assert_eq!(world.script.count("wait"), 1);
}

#[tokio::test]
async fn a_peer_goes_on_with_the_wait_of_a_stopped_replica() {
    let world = World::new();
    let id = asleep(&world, polling(3, 150)).await;
    world.runs.shutdown(Duration::from_secs(2)).await;
    assert_eq!(world.get(&id).await.status, RunStatus::Running);
    let peer = world.peer("b");
    assert_eq!(peer.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&id));
    let run = peer.settled(&id).await;
    assert_eq!((run.status, &run.state["wait"]), (RunStatus::Completed, &json!(3)));
    assert_eq!([world.script.count("wait"), peer.script.count("wait")], [1, 2]);
}

/// Long waits span many restarts; a look that worked shows that the run does
/// not crash its server.
#[tokio::test]
async fn a_look_resets_the_crash_guard() {
    let world = World::on(MemoryStore::new(), MemoryBlobStore::default(), "a", 1);
    let id = asleep(&world, polling(3, 40)).await;
    world.runs.shutdown(Duration::from_secs(2)).await;
    let peer = World::on(world.store.clone(), world.blobs.clone(), "b", 1);
    peer.runs.take_over_abandoned().await.unwrap();
    assert_eq!(world.store.runs().get(&id).await.unwrap().unwrap().recovery_attempts, 1);
    eventually("the step looks", || async { peer.script.count("wait") == 1 }).await;
    eventually("the look is stored", || async { peer.get(&id).await.state["wait"] == 2 }).await;
    assert_eq!(peer.get(&id).await.recovery_attempts, 0);
    assert_eq!(peer.settled(&id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn terminate_ends_the_wait_and_a_retry_starts_it_anew() {
    let world = World::new();
    let id = asleep(&world, polling(2, HOUR)).await;
    let run = world.peer("b").runs.terminate(&Caller::System, &id).await.unwrap();
    assert_eq!((run.status, run.step_statuses["wait"]), (RunStatus::Failed, StepStatus::Failed));
    let run = world.settled(&id).await;
    assert_eq!((run.status, world.script.count("wait")), (RunStatus::Failed, 1));

    world.runs.retry(&Caller::System, &id).await.unwrap();
    // It looks at once, and for the first time: the old deadline is gone.
    eventually("the step looks", || async { world.script.count("wait") == 2 }).await;
    eventually("the look is stored", || async { world.get(&id).await.state["wait"] == 1 }).await;
    world.runs.terminate(&Caller::System, &id).await.unwrap();
}

#[tokio::test]
async fn a_guard_that_turns_false_does_not_skip_a_step_that_has_begun() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "set": {"go": true}},
        {"id": "b", "type": "parallel", "targets": ["wait", "off"]},
        {"id": "wait", "type": "poll", "looks": 2, "pause_ms": 60, "when": "go", "next": "END"},
        {"id": "off", "type": "work", "set": {"go": false}, "next": "END"},
    ]);
    let run = world.run(steps).await;
    assert_eq!((run.status, &run.state["go"], &run.state["wait"]), (RunStatus::Completed, &json!(false), &json!(2)));
}

#[tokio::test]
async fn on_finish_waits_in_place() {
    let world = World::new();
    let finish = json!([{"id": "wait", "type": "poll", "looks": 3, "pause_ms": 1}, {"id": "tell", "type": "notify"}]);
    world.save(json!({"id": "wf", "steps": [{"id": "a", "type": "work"}], "on_finish": finish})).await;
    let id = world.start_saved("wf").await;
    let run = world.settled(&id).await;
    assert_eq!(run.state["_on_finish"]["steps"]["wait"]["status"], "finished");
    assert_eq!(world.script.count("wait"), 3);
    // What an earlier look stored is there for the next step.
    let seen = world.script.seen("tell");
    assert_eq!((&seen["wait"], &seen["wait_began"]), (&json!(3), &json!(true)));
}

/// The attempts a look had used up belong to the run that ended.
#[tokio::test]
async fn a_retried_run_has_all_its_attempts_again() {
    let world = World::new();
    let id = asleep(&world, polling(2, HOUR)).await;
    world.runs.terminate(&Caller::System, &id).await.unwrap();
    world.settled(&id).await;
    let checkpoints = world.store.checkpointer();
    let mut checkpoint = checkpoints.load(&id).await.unwrap().unwrap();
    checkpoint.seq += 1;
    checkpoint.tokens[0].attempt = 3;
    checkpoints.commit(&checkpoint).await.unwrap();
    world.runs.retry(&Caller::System, &id).await.unwrap();
    eventually("the step looks", || async { world.script.count("wait") == 2 }).await;
    eventually("the look is stored", || async { world.get(&id).await.state["wait"] == 1 }).await;
    assert_eq!(checkpoints.load(&id).await.unwrap().unwrap().tokens[0].attempt, 1);
    world.runs.terminate(&Caller::System, &id).await.unwrap();
}
