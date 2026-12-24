use std::sync::Arc;
use std::time::Duration;

use carrier_graph::{
    control, Checkpointer, Command, Engine, EngineError, Graph, Interrupt, MemoryCheckpointer, NodeContext,
    NodeOutcome, Progress, ResumeError, State, StoreError,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::support::*;

fn start(engine: &Engine) -> (carrier_graph::RunHandle, tokio::task::JoinHandle<Result<Progress, EngineError>>) {
    let (handle, inbox) = control();
    let engine = engine.clone();
    let run = tokio::spawn(async move { engine.execute(RUN, Command::Start(State::new()), inbox).await });
    (handle, run)
}

/// Holds an execution open until the token is cancelled.
fn gate(open: &CancellationToken) -> Arc<dyn carrier_graph::Node> {
    let open = open.clone();
    step(move |ctx| {
        let open = open.clone();
        async move {
            open.cancelled().await;
            Ok(bump(&ctx))
        }
    })
}

async fn until_suspended(b: &Bench) {
    while b.store.load(RUN).await.unwrap().is_none_or(|c| c.suspended().next().is_none()) {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_live_run_takes_a_value_while_another_branch_works() {
    let open = CancellationToken::new();
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["person", "long"]))
            .task("person", ask(), to("j"))
            .task("long", gate(&open), to("j"))
            .join("j", to("END")),
    ));
    let (handle, run) = start(&b.engine);
    until_suspended(&b).await;
    handle.resume("person", json!("ok")).await.unwrap();
    assert_eq!(handle.resume("ghost", json!(1)).await, Err(ResumeError::NotWaiting));
    open.cancel();
    assert_eq!(completed(run.await.unwrap().unwrap()), json!({"f": 1, "person": "ok", "long": 1, "j": 1}));
    assert_eq!(handle.resume("person", json!(1)).await, Err(ResumeError::NotExecuting));
}

#[tokio::test]
async fn a_value_that_beats_the_suspension_is_held() {
    let open = CancellationToken::new();
    let held = open.clone();
    let node = step(move |ctx: NodeContext| {
        let open = held.clone();
        async move {
            if let Some(value) = ctx.resume {
                return Ok(NodeOutcome::set("got", value));
            }
            open.cancelled().await;
            Ok(NodeOutcome::suspend(Interrupt::new("agent", json!(null))))
        }
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", node, to("END"))));
    let (handle, run) = start(&b.engine);
    let resume = tokio::spawn(async move { handle.resume("a", json!("early")).await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!resume.is_finished());
    open.cancel();
    assert_eq!(resume.await.unwrap(), Ok(()));
    assert_eq!(completed(run.await.unwrap().unwrap()), json!({"got": "early"}));
}

#[tokio::test]
async fn an_early_value_is_refused_when_the_step_finishes() {
    let open = CancellationToken::new();
    let b = Bench::new(graph("a", Graph::builder().task("a", gate(&open), to("END"))));
    let (handle, run) = start(&b.engine);
    let resume = tokio::spawn(async move { handle.resume("a", json!(1)).await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    open.cancel();
    assert_eq!(resume.await.unwrap(), Err(ResumeError::NotWaiting));
    completed(run.await.unwrap().unwrap());
}

/// Whatever the timing, a value is either applied or its sender told to use
/// `Command::Resume`; it is never lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_racing_the_end_of_the_execution_is_not_lost() {
    for spins in 0..60 {
        let b = Bench::new(graph("a", Graph::builder().task("a", ask(), to("END"))));
        let (handle, run) = start(&b.engine);
        until_suspended(&b).await;
        for _ in 0..spins {
            tokio::task::yield_now().await;
        }
        let sent = handle.resume("a", json!(1)).await;
        let progress = run.await.unwrap().unwrap();
        match sent {
            Ok(()) => assert_eq!(completed(progress), json!({"a": 1})),
            Err(ResumeError::NotExecuting) => {
                assert_eq!(waiting(progress), ["a"]);
                assert_eq!(completed(b.resume("a", 1).await), json!({"a": 1}));
            }
            Err(ResumeError::NotWaiting) => panic!("the step was waiting"),
        }
    }
}

#[tokio::test]
async fn stop_aborts_steps_and_recover_continues() {
    let detached = CancellationToken::new();
    let seen = detached.clone();
    let node = step(move |ctx: NodeContext| {
        let seen = seen.clone();
        async move {
            if ctx.recovered {
                return Ok(bump(&ctx));
            }
            let cancel = ctx.cancel.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                seen.cancel();
            });
            std::future::pending().await
        }
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", node, to("END"))));
    let (handle, run) = start(&b.engine);
    tokio::time::sleep(Duration::from_millis(10)).await;
    handle.stop();
    assert_eq!(run.await.unwrap().unwrap(), Progress::Stopped);
    tokio::time::timeout(Duration::from_secs(1), detached.cancelled()).await.unwrap();
    assert_eq!(completed(b.run(Command::Recover).await), json!({"a": 1}));
    assert_eq!(b.checkpoint().await.visits["a"], 1);
}

#[tokio::test]
async fn stop_before_the_start_runs_nothing() {
    let b = Bench::new(graph("a", Graph::builder().task("a", count(), to("END"))));
    let (handle, inbox) = control();
    handle.stop();
    let progress = b.engine.execute(RUN, Command::Start(State::new()), inbox).await.unwrap();
    assert_eq!(progress, Progress::Stopped);
    assert!(b.journal.lines().is_empty());
    assert_eq!(completed(b.run(Command::Recover).await), json!({"a": 1}));
}

#[tokio::test]
async fn a_second_engine_fences_the_first_one_out() {
    let open = CancellationToken::new();
    let store = Arc::new(MemoryCheckpointer::default());
    let build = |node| graph("a", Graph::builder().task("a", node, to("b")).task("b", count(), to("END")));
    let told = CancellationToken::new();
    let (gate_open, tell) = (open.clone(), told.clone());
    let watched = step(move |ctx: NodeContext| {
        let (open, tell) = (gate_open.clone(), tell.clone());
        async move {
            let cancel = ctx.cancel.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                tell.cancel();
            });
            open.cancelled().await;
            Ok(NodeOutcome::set("a", "stale"))
        }
    });
    let old = Bench::with_store(build(watched), store.clone(), store.clone());
    let new = Bench::with_store(build(count()), store.clone(), store.clone());
    let (_handle, run) = start(&old.engine);
    tokio::time::sleep(Duration::from_millis(10)).await;

    assert_eq!(completed(new.run(Command::Recover).await), json!({"a": 1, "b": 1}));
    open.cancel();
    assert!(matches!(run.await.unwrap(), Err(EngineError::Store(StoreError::Stale { .. }))));
    tokio::time::timeout(Duration::from_secs(1), told.cancelled()).await.unwrap();
    assert_eq!(new.checkpoint().await.state["a"], 1);
    assert_eq!(store.load_entry(RUN, "b").await.unwrap().unwrap()["a"], 1);
    assert_eq!(old.journal.count("finish a Done"), 0);
}

/// A runtime that shuts down cancels the steps, possibly before the engine.
#[test]
fn a_step_cancelled_by_the_end_of_the_process_has_not_failed() {
    let runtime = || tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let (began, begun) = std::sync::mpsc::channel();
    let hang = step(move |ctx| {
        let began = began.clone();
        async move {
            if began.send(()).is_ok() {
                std::future::pending::<()>().await;
            }
            Ok(bump(&ctx))
        }
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", hang, to("END"))));
    let dying = runtime();
    let (engine, handle) = (b.engine.clone(), dying.handle().clone());
    let (_control, inbox) = control();
    let run = std::thread::spawn(move || handle.block_on(engine.execute(RUN, Command::Start(State::new()), inbox)));
    begun.recv().unwrap();
    dying.shutdown_background();
    assert!(matches!(run.join().unwrap(), Ok(Progress::Stopped)));

    drop(begun);
    completed(runtime().block_on(b.run(Command::Recover)));
}
