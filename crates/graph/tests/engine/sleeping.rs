//! `NodeOutcome::Again`: a step that asks to be run again later.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use carrier_graph::{
    control, Checkpoint, Command, Graph, Interrupt, MemoryCheckpointer, NodeContext, NodeError, NodeOutcome, NodeSpec,
    Progress, ResumeError, RetryPolicy, State, StoreError, TokenStatus,
};
use chrono::Utc;
use serde_json::json;

use crate::support::*;

const LONG: Duration = Duration::from_secs(3600);

fn polling(times: i64, pause: Duration) -> Graph {
    graph("a", Graph::builder().task("a", poll(times, pause), to("b")).task("b", count(), to("END")))
}

/// Make the only token's time come.
async fn wake_now(b: &Bench) {
    use carrier_graph::Checkpointer;
    let mut checkpoint = b.checkpoint().await;
    checkpoint.seq += 1;
    checkpoint.tokens[0].status = TokenStatus::Delayed { until: Utc::now() };
    b.store.commit(&checkpoint).await.unwrap();
}

#[tokio::test]
async fn it_runs_again_in_the_same_visit_and_attempt() {
    let b = Bench::new(polling(3, Duration::from_millis(5)));
    assert_eq!(completed(b.start().await), json!({"a_looks": 3, "a": [1, 1, false], "b": 1}));
    assert_eq!(
        b.journal.lines(),
        [
            "start a 1.1",
            "sleep a",
            "wake a 1.1",
            "sleep a",
            "wake a 1.1",
            "finish a Done",
            "start b 1.1",
            "finish b Done"
        ]
    );
}

#[tokio::test]
async fn looking_again_does_not_count_as_a_loop() {
    let a = NodeSpec { max_visits: Some(2), ..NodeSpec::task(poll(5, Duration::ZERO), to("n")) };
    let b = Bench::new(graph("a", Graph::builder().node("a", a).task("n", count(), until("n", 2, "a", "END"))));
    let state = completed(b.start().await);
    assert_eq!((&state["a"], &state["n"]), (&json!([2, 1, false]), &json!(2)));
}

#[tokio::test]
async fn a_stop_while_asleep_keeps_the_time_and_the_scratch() {
    let b = Bench::new(polling(2, LONG));
    let asleep = b.stopped_after(Command::Start(State::new())).await;
    assert_eq!((&asleep.state["a_looks"], asleep.visits["a"]), (&json!(1), 1));
    let token = &asleep.tokens[0];
    assert_eq!((token.recovered, &token.scratch), (false, &Some(json!({"looks": 1}))));
    let TokenStatus::Delayed { until } = token.status else { panic!("{token:?}") };
    assert!(until > Utc::now() + Duration::from_secs(3500));
    // Whoever takes the run over waits for the same moment.
    let again = b.stopped_after(Command::Recover).await;
    assert_eq!(again.tokens, asleep.tokens);
    assert_eq!(serde_json::from_value::<Checkpoint>(json!(again)).unwrap(), again);

    wake_now(&b).await;
    assert_eq!(completed(b.run(Command::Recover).await)["a"], json!([1, 1, false]));
    assert_eq!(b.journal.count("start a 1.1"), 1);
}

#[tokio::test]
async fn an_execution_that_lost_the_run_does_not_wake_the_step() {
    let b = Bench::new(polling(2, Duration::from_millis(60)));
    let (_handle, inbox) = control();
    let engine = b.engine.clone();
    let old = tokio::spawn(async move { engine.execute(RUN, Command::Start(State::new()), inbox).await });
    while b.journal.count("sleep a") == 0 {
        tokio::task::yield_now().await;
    }
    assert_eq!(completed(b.run(Command::Recover).await)["a_looks"], 2);
    let lost = old.await.unwrap();
    assert!(matches!(lost, Err(carrier_graph::EngineError::Store(StoreError::Stale { .. }))), "{lost:?}");
    assert_eq!(b.journal.count("wake a 1.1"), 1);
}

/// Death at every commit, before and after the write: the looks already made
/// are not repeated, except the one that was cut off.
#[tokio::test]
async fn it_survives_death_at_every_commit() {
    for death in [Death::BeforeWrite, Death::AfterWrite] {
        let mut commits = 0;
        loop {
            let inner = Arc::new(MemoryCheckpointer::default());
            let store = Arc::new(Dying { inner: inner.clone(), death, left: Mutex::new(Some(commits)) });
            let b = Bench::with_store(polling(3, Duration::from_millis(1)), store, inner);
            let first = b.try_run(Command::Start(State::new())).await;
            let died = first.is_err();
            let progress = match first {
                Ok(progress) => progress,
                Err(_) if commits == 0 && death == Death::BeforeWrite => b.start().await,
                Err(_) => b.run(Command::Recover).await,
            };
            let context = format!("died at commit {commits}, {death:?}");
            let Progress::Completed(state) = progress else { panic!("{context}: {progress:?}") };
            assert_eq!((&state["a_looks"], &state["b"]), (&json!(3), &json!(1)), "{context}");
            assert_eq!((&state["a"][0], &state["a"][1]), (&json!(1), &json!(1)), "{context}");
            assert_eq!(b.checkpoint().await.visits, [("a".to_owned(), 1), ("b".to_owned(), 1)].into(), "{context}");
            if !died {
                break;
            }
            commits += 1;
        }
        // start; a: running, asleep, running, asleep, running, done; b: running, done.
        assert_eq!(commits, 9);
    }
}

/// Only an execution that was cut off counts as recovered, not a look after a
/// restart that happened while the step slept.
#[tokio::test]
async fn only_an_interrupted_look_is_recovered() {
    // Commits: start, running, asleep, running, done.
    for (left, death, recovered) in
        [(2, Death::AfterWrite, false), (3, Death::AfterWrite, true), (4, Death::BeforeWrite, true)]
    {
        let inner = Arc::new(MemoryCheckpointer::default());
        let store = Arc::new(Dying { inner: inner.clone(), death, left: Mutex::new(Some(left)) });
        let b = Bench::with_store(polling(2, Duration::ZERO), store, inner);
        assert!(b.try_run(Command::Start(State::new())).await.is_err());
        assert_eq!(completed(b.run(Command::Recover).await)["a"], json!([1, 1, recovered]), "commit {left} {death:?}");
    }
}

#[tokio::test]
async fn a_failed_look_backs_off_and_goes_on_with_its_scratch() {
    let node = step(|ctx: NodeContext| async move {
        match (&ctx.scratch, ctx.attempt) {
            (None, _) => Ok(NodeOutcome::again(Duration::ZERO, json!("deadline"))),
            (Some(_), 1) => Err(NodeError::transient("blip")),
            (Some(scratch), attempt) => Ok(NodeOutcome::set("got", json!([scratch, attempt]))),
        }
    });
    let retry = RetryPolicy { max_attempts: 2, initial: Duration::ZERO, max: Duration::ZERO };
    let b = Bench::new(graph("a", Graph::builder().node("a", NodeSpec { retry, ..NodeSpec::task(node, to("END")) })));
    assert_eq!(completed(b.start().await), json!({"got": ["deadline", 2]}));
}

#[tokio::test]
async fn other_branches_go_on_and_a_join_waits() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "x"]))
            .task("a", poll(2, Duration::from_millis(20)), to("j"))
            .task("x", count(), to("j"))
            .join("j", to("END")),
    ));
    let state = completed(b.start().await);
    assert_eq!((&state["a_looks"], &state["x"], &state["j"]), (&json!(2), &json!(1), &json!(1)));
    let lines = b.journal.lines();
    let at = |line: &str| lines.iter().position(|l| l == line).unwrap();
    assert!(at("finish x Done") < at("wake a 1.1") && at("finish a Done") < at("start j 1.1"), "{lines:?}");
}

/// It may still suspend, so a value that comes early is held; it is refused
/// once the step finishes.
#[tokio::test]
async fn a_value_for_a_sleeping_step_is_held() {
    for suspends in [true, false] {
        let node = step(move |ctx: NodeContext| async move {
            Ok(match (ctx.scratch, ctx.resume) {
                (_, Some(value)) => NodeOutcome::set("got", value),
                (None, _) => NodeOutcome::again(Duration::from_millis(20), json!(1)),
                (Some(_), _) if suspends => NodeOutcome::suspend(Interrupt::new("agent", json!(null))),
                (Some(_), _) => NodeOutcome::done(),
            })
        });
        let b = Bench::new(graph("a", Graph::builder().task("a", node, to("END"))));
        let (handle, inbox) = control();
        let engine = b.engine.clone();
        let run = tokio::spawn(async move { engine.execute(RUN, Command::Start(State::new()), inbox).await });
        while b.journal.count("sleep a") == 0 {
            tokio::task::yield_now().await;
        }
        let sent = handle.resume("a", json!("early")).await;
        let state = completed(run.await.unwrap().unwrap());
        if suspends {
            assert_eq!((sent, state), (Ok(()), json!({"got": "early"})));
        } else {
            assert_eq!((sent, state), (Err(ResumeError::NotWaiting), json!({})));
        }
    }
}

/// `restart_from` goes back to what the step first started from.
#[tokio::test]
async fn the_entry_of_a_step_is_not_overwritten_by_its_looks() {
    use carrier_graph::Checkpointer;
    let b = Bench::new(polling(2, Duration::ZERO));
    completed(b.start().await);
    assert_eq!(b.store.load_entry(RUN, "a").await.unwrap(), Some(State::new()));
}

/// `Some(null)` is a scratch and a value like any other, also once stored.
#[tokio::test]
async fn null_is_kept_by_a_restart() {
    let node = step(|ctx: NodeContext| async move {
        Ok(match (ctx.scratch, ctx.resume) {
            (_, Some(value)) => NodeOutcome::set("got", value),
            (None, _) => NodeOutcome::again(LONG, json!(null)),
            (Some(_), _) => NodeOutcome::suspend(Interrupt::new("agent", json!(null))),
        })
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", node, to("END"))));
    let asleep = b.stopped_after(Command::Start(State::new())).await;
    assert_eq!(serde_json::from_value::<Checkpoint>(json!(asleep)).unwrap(), asleep);
    assert_eq!(asleep.tokens[0].scratch, Some(json!(null)));
    wake_now(&b).await;
    assert_eq!(waiting(b.run(Command::Recover).await), ["a"]);
    let mut answered = b.checkpoint().await;
    answered.tokens[0].status = TokenStatus::Ready;
    answered.tokens[0].resume = Some(json!(null));
    assert_eq!(serde_json::from_value::<Checkpoint>(json!(answered)).unwrap(), answered);
    // Absent is absent.
    answered.tokens[0].resume = None;
    assert_eq!(serde_json::from_value::<Checkpoint>(json!(answered)).unwrap(), answered);
}
