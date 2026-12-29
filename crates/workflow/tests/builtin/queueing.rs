//! A workflow with a concurrency limit, on several processes.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, RunStatus};
use carrier_core::{json, Value};

use crate::database::{on_each_database, Database};
use crate::world::{Ground, World};

on_each_database!(processes_share_one_limit, a_killed_process_loses_neither_slot_nor_place);

const PATIENCE: Duration = Duration::from_secs(60);

/// Runs between `enter` and `leave`, and the most there ever were.
#[derive(Default)]
struct Inside {
    now: usize,
    most: usize,
    entered: Vec<Value>,
}

fn definition(limit: u32) -> Value {
    json!({"id": "wf", "max_concurrency": limit, "steps": [
        {"id": "enter", "type": "python", "code": "output = 1"},
        {"id": "work", "type": "python", "code": "output = 1"},
        {"id": "leave", "type": "python", "code": "output = 1"},
        {"id": "ok", "type": "human_approval", "output_key": "ok"},
        {"id": "again", "type": "python", "code": "output = 1"},
        {"id": "done", "type": "python", "code": "output = 1"},
    ]})
}

fn ground(database: Database) -> (Ground, Arc<Mutex<Inside>>) {
    let (ground, inside) = (Ground::new(database), Arc::<Mutex<Inside>>::default());
    for step in ["enter", "again"] {
        let inside = Arc::clone(&inside);
        ground.outside.script(step, move |state, _| {
            let mut inside = inside.lock().unwrap();
            inside.now += 1;
            inside.most = inside.most.max(inside.now);
            inside.entered.push(state["name"].clone());
            json!(1)
        });
    }
    for step in ["leave", "done"] {
        let inside = Arc::clone(&inside);
        ground.outside.script(step, move |_, _| {
            inside.lock().unwrap().now -= 1;
            json!(1)
        });
    }
    ground.outside.script("work", |_, _| json!(1));
    (ground, inside)
}

async fn until(world: &World, id: &str, what: &str, check: impl Fn(&carrier_core::model::Run) -> bool) {
    let waited = async {
        while !check(&world.get(id).await) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let ended = tokio::time::timeout(PATIENCE, waited).await;
    assert!(ended.is_ok(), "run {id} never {what}: {:?}", world.get(id).await);
}

async fn processes_share_one_limit(database: Database) {
    let (ground, inside) = ground(database);
    let processes = [World::on(ground.clone(), "one").await, World::on(ground, "other").await];
    processes[0].save(definition(2)).await;
    let mut ids = Vec::new();
    for n in 0..8 {
        ids.push(processes[n % 2].start("wf", json!({ "name": n })).await);
    }
    for id in &ids {
        until(&processes[0], id, "paused", |run| run.status == RunStatus::WaitingApproval).await;
    }
    for (n, id) in ids.iter().enumerate() {
        processes[(n + 1) % 2].runs.approve(&Caller::System, id, Decision::default()).await.unwrap();
    }
    for id in &ids {
        until(&processes[0], id, "ended", |run| run.status == RunStatus::Completed).await;
        assert!(processes[0].get(id).await.state.keys().all(|key| !key.starts_with("_queue_wait_")));
    }
    let inside = inside.lock().unwrap();
    assert_eq!((inside.now, inside.entered.len()), (0, 16));
    assert!(inside.most <= 2, "{} at once", inside.most);
}

async fn a_killed_process_loses_neither_slot_nor_place(database: Database) {
    let (ground, inside) = ground(database);
    ground.outside.stuck.lock().unwrap().insert("work".into());
    let process = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let within = ground.clone();
    let started = process.spawn(async move {
        let world = World::on(within, "first").await;
        world.save(definition(1)).await;
        let holder = world.start("wf", json!({"name": "holder"})).await;
        until(&world, &holder, "began", |run| run.current_step.as_deref() == Some("work")).await;
        let waiter = world.start("wf", json!({"name": "waiter"})).await;
        until(&world, &waiter, "queued", |run| run.state.contains_key("_queue_wait_enter")).await;
        (world, holder, waiter)
    });
    let (first, holder, waiter) = started.await.unwrap();
    drop(first);
    tokio::task::spawn_blocking(move || process.shutdown_timeout(Duration::from_secs(10))).await.unwrap();
    ground.outside.stuck.lock().unwrap().clear();

    let next = World::on(ground, "next").await;
    // Came later, but asks before anybody takes the others over.
    let late = next.start("wf", json!({"name": "late"})).await;
    until(&next, &late, "queued", |run| run.state.contains_key("_queue_wait_enter")).await;
    for id in [&waiter, &holder] {
        let run = next.get(id).await;
        if let Some(owner) = &run.owner_id {
            next.store.runs().release(id, owner, run.epoch, true).await.unwrap();
        }
    }
    assert_eq!(next.runs.take_over_abandoned().await.unwrap().len(), 2);
    for id in [&holder, &waiter, &late] {
        until(&next, id, "paused", |run| run.status == RunStatus::WaitingApproval).await;
    }
    let inside = inside.lock().unwrap();
    assert_eq!((json!(inside.entered), inside.most), (json!(["holder", "waiter", "late"]), 1));
}
