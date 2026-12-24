//! A process goes away and another one, on the same database, continues.

use std::time::Duration;

use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, RunStatus, StepStatus};
use carrier_core::{json, Value};

use crate::database::{on_each_database, Database};
use crate::world::{Ground, World};

on_each_database!(a_paused_run_is_approved_in_the_next_process, a_killed_process_loses_only_the_step_it_was_in);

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
