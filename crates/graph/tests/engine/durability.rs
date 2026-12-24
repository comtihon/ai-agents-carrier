use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use carrier_graph::{
    Checkpoint, Command, EngineError, Graph, MemoryCheckpointer, NodeContext, NodeError, NodeKind, NodeSpec, Progress,
    RetryPolicy, Route, State, StoreError, TokenStatus,
};
use serde_json::{json, Value};

use crate::support::*;

/// A bit of everything, looping twice through the whole.
fn everything() -> Graph {
    let flaky = step(|ctx: NodeContext| async move {
        if ctx.attempt == 1 {
            Err(NodeError::transient("again"))
        } else {
            Ok(bump(&ctx))
        }
    });
    let late = step(|ctx: NodeContext| async move {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        Ok(bump(&ctx))
    });
    let retry = RetryPolicy { max_attempts: 2, initial: Duration::ZERO, max: Duration::ZERO };
    let delayed = router(&["race"], |_| Ok(Route { delay: Some(Duration::ZERO), ..route("race") }));
    graph(
        "start",
        Graph::builder()
            .task("start", count(), fan(&["person", "g"]))
            .task("person", ask(), to("j"))
            .task("g", count(), fan(&["x", "y"]))
            .task("x", count(), to("k"))
            .node("y", NodeSpec { retry, ..NodeSpec::task(flaky, to("k")) })
            .join("k", to("j"))
            .join("j", delayed)
            .task("race", count(), fan(&["p", "q"]))
            .task("p", count(), to("w"))
            .task("q", late, to("w"))
            .kind("w", NodeKind::FirstWins, to("tail"))
            .task("tail", count(), until("tail", 2, "start", "END")),
    )
}

/// Drive a run to its end: answer what it asks, recover when it dies.
async fn drive(b: &Bench) -> (Value, BTreeMap<String, u32>, usize) {
    let mut deaths = 0;
    let mut command = Command::Start(State::new());
    loop {
        command = match b.try_run(command.clone()).await {
            Ok(Progress::Completed(state)) => return (Value::Object(state), b.checkpoint().await.visits, deaths),
            Ok(Progress::Paused { waiting, .. }) => {
                Command::Resume { node: waiting[0].node.clone(), value: json!("ok") }
            }
            Ok(other) => panic!("{other:?}"),
            Err(EngineError::UnknownRun(_)) => Command::Start(State::new()),
            Err(EngineError::Store(StoreError::Backend(_))) => {
                deaths += 1;
                Command::Recover
            }
            Err(error) => panic!("{error}"),
        };
    }
}

#[tokio::test]
async fn a_run_survives_death_at_every_commit() {
    let expected = drive(&Bench::new(everything())).await;
    assert_eq!((&expected.0["j"], &expected.0["w"], &expected.0["tail"]), (&json!(2), &json!(2), &json!(2)));
    for death in [Death::BeforeWrite, Death::AfterWrite] {
        let mut commits = 0;
        loop {
            let inner = Arc::new(MemoryCheckpointer::default());
            let store = Arc::new(Dying { inner: inner.clone(), death, left: Mutex::new(Some(commits)) });
            let (state, visits, deaths) = drive(&Bench::with_store(everything(), store, inner)).await;
            assert_eq!((&state, &visits), (&expected.0, &expected.1), "died at commit {commits}, {death:?}");
            if deaths == 0 {
                break;
            }
            commits += 1;
        }
        assert!(commits > 30, "only {commits} commit points");
    }
}

#[tokio::test]
async fn an_interrupted_step_knows_it_runs_again() {
    let node = step(|ctx: NodeContext| async move { Ok(carrier_graph::NodeOutcome::set("recovered", ctx.recovered)) });
    let inner = Arc::new(MemoryCheckpointer::default());
    // Commits: start, `a` running, `a` finished.
    let store = Arc::new(Dying { inner: inner.clone(), death: Death::BeforeWrite, left: Mutex::new(Some(2)) });
    let b = Bench::with_store(graph("a", Graph::builder().task("a", node, to("END"))), store, inner);
    assert!(b.try_run(Command::Start(State::new())).await.is_err());
    assert_eq!(completed(b.run(Command::Recover).await), json!({"recovered": true}));
}

#[tokio::test]
async fn route_delay_and_back_off_survive_a_restart() {
    let wait = Duration::from_millis(80);
    let delayed = router(&["b"], move |_| Ok(Route { delay: Some(wait), ..route("b") }));
    let flaky = step(|ctx: NodeContext| async move {
        if ctx.attempt == 1 {
            Err(NodeError::transient("again"))
        } else {
            Ok(bump(&ctx))
        }
    });
    let retry = RetryPolicy { max_attempts: 2, initial: wait, max: wait };
    let graphs = [
        graph("a", Graph::builder().task("a", count(), delayed).task("b", count(), to("END"))),
        graph("a", Graph::builder().node("a", NodeSpec { retry, ..NodeSpec::task(flaky, to("END")) })),
    ];
    for graph in graphs {
        let b = Bench::new(graph);
        let waiting = b.stopped_after(Command::Start(State::new())).await.tokens.remove(0).status;
        let TokenStatus::Delayed { until } = waiting else { panic!("{waiting:?}") };
        // The original deadline holds: not started over, not skipped.
        let recovered = b.stopped_after(Command::Recover).await.tokens.remove(0).status;
        assert_eq!(recovered, waiting);
        completed(b.run(Command::Recover).await);
        assert!(chrono::Utc::now() >= until);
    }
}

#[tokio::test]
async fn a_checkpoint_round_trips_through_json() {
    let b = Bench::new(everything());
    waiting(b.start().await);
    let checkpoint = b.checkpoint().await;
    let stored = serde_json::to_value(&checkpoint).unwrap();
    let person = stored["tokens"].as_array().unwrap().iter().find(|t| t["node"] == "person").unwrap();
    assert_eq!(person["status"], "suspended");
    assert_eq!(person["interrupt"]["kind"], "approval");
    assert_eq!(person["forks"][0]["node"], "start");
    assert_eq!(serde_json::from_value::<Checkpoint>(stored).unwrap(), checkpoint);
}
