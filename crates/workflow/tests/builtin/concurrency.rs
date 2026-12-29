//! A run whose document agents and people write to while it executes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use carrier_core::model::RunStatus;
use carrier_core::{json, Value};

use crate::database::{on_each_database, Database};
use crate::world::World;

on_each_database!(live_writes_survive_a_busy_run);

const STEPS: usize = 12;

/// Two branches of many short steps, so that commits follow each other closely.
fn definition() -> Value {
    let branch = |name: &str| {
        let step = |i: usize| {
            let next = if i + 1 == STEPS { "both".to_owned() } else { format!("{name}{}", i + 1) };
            json!({"id": format!("{name}{i}"), "type": "python", "code": "output = 1", "next": next})
        };
        (0..STEPS).map(step).collect::<Vec<_>>()
    };
    let mut steps = vec![json!({"id": "fan", "type": "parallel", "targets": ["a0", "b0"]})];
    steps.extend(branch("a").into_iter().chain(branch("b")));
    steps.push(json!({"id": "both", "type": "join"}));
    json!({ "steps": steps })
}

async fn live_writes_survive_a_busy_run(database: Database) {
    let world = World::new(database).await;
    for i in 0..STEPS {
        for name in ["a", "b"] {
            world.outside().script(&format!("{name}{i}"), |_, _| json!(1));
        }
    }
    let id = world.begin(definition(), json!({})).await;
    let busy = Arc::new(AtomicBool::new(true));
    let writers =
        ["_pending_answer", "_agent_progress_a0", "_runner_workspace_b0", "_quota_checkpoint_b1"].map(|key| {
            let (runs, busy, id) = (world.store.runs(), Arc::clone(&busy), id.clone());
            tokio::spawn(async move {
                let mut round = 0;
                while busy.load(Ordering::Relaxed) {
                    round += 1;
                    let fields = json!({ (format!("state.{key}")): round }).as_object().unwrap().clone();
                    runs.patch(&id, fields).await.unwrap();
                    tokio::task::yield_now().await;
                    let state = runs.get(&id).await.unwrap().unwrap().state;
                    assert_eq!(state.get(key), Some(&json!(round)), "{key} was undone");
                }
                round
            })
        });
    let run = world.settled(&id).await;
    busy.store(false, Ordering::Relaxed);
    assert_eq!(run.status, RunStatus::Completed);
    for writer in writers {
        assert!(writer.await.unwrap() > 0);
    }
    let run = world.get(&id).await;
    assert!((0..STEPS).all(|i| run.state[&format!("a{i}")] == 1 && run.state[&format!("b{i}")] == 1));
    let starts = run.routing_log.iter().filter(|entry| entry["event"] == "node_start").count();
    assert_eq!(starts, 2 * STEPS + 2);
}
