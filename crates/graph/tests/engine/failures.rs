use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use carrier_graph::{
    Checkpointer, Command, EngineError, Graph, Interrupt, JoinPolicy, NodeContext, NodeError, NodeKind, NodeOutcome,
    NodeSpec, Progress, RetryPolicy, State,
};
use serde_json::json;

use crate::support::*;

fn retry(max_attempts: u32) -> RetryPolicy {
    RetryPolicy { max_attempts, initial: Duration::from_millis(1), max: Duration::from_millis(2) }
}

/// Fails until its n-th run, with the given error.
fn fails_before(n: u32, error: fn(&str) -> NodeError) -> Arc<dyn carrier_graph::Node> {
    let runs = Arc::new(AtomicU32::new(0));
    step(move |ctx| {
        let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            if run < n {
                Err(error("boom"))
            } else {
                Ok(bump(&ctx))
            }
        }
    })
}

#[tokio::test]
async fn transient_errors_are_retried_within_the_policy() {
    let spec = |node| NodeSpec { retry: retry(3), ..NodeSpec::task(node, to("END")) };
    let transient: fn(&str) -> NodeError = |e| NodeError::Transient(e.into());

    let b = Bench::new(graph("a", Graph::builder().node("a", spec(fails_before(3, transient)))));
    assert_eq!(completed(b.start().await), json!({"a": 1}));
    assert_eq!(
        b.journal.lines(),
        ["start a 1.1", "retry a 2 boom", "start a 1.2", "retry a 3 boom", "start a 1.3", "finish a Done",]
    );

    let b = Bench::new(graph("a", Graph::builder().node("a", spec(fails_before(4, transient)))));
    assert_eq!(failed(b.start().await), "a: boom");

    let b = Bench::new(graph("a", Graph::builder().node("a", spec(fails_before(2, |e| NodeError::Fatal(e.into()))))));
    assert_eq!(failed(b.start().await), "a: boom");
    assert_eq!(b.journal.count("start a 1.2"), 0);
}

#[tokio::test]
async fn retry_continues_at_the_failed_step() {
    let b = Bench::new(graph(
        "a",
        Graph::builder().task("a", count(), to("b")).task(
            "b",
            fails_before(2, |e| NodeError::Fatal(e.into())),
            to("END"),
        ),
    ));
    assert_eq!(failed(b.start().await), "b: boom");
    // Recovering reports the failure again and runs nothing.
    assert_eq!(failed(b.run(Command::Recover).await), "b: boom");
    assert_eq!(completed(b.retry().await), json!({"a": 1, "b": 1}));
    assert!(!b.mend().await);
    assert!(matches!(b.try_run(Command::Start(State::new())).await, Err(EngineError::AlreadyStarted(_))));
}

/// Otherwise an agent that reported a failure would fail every retry unasked.
#[tokio::test]
async fn retry_does_not_replay_the_value_that_failed_the_step() {
    let agent = step(|ctx: NodeContext| async move {
        match (ctx.resume, ctx.scratch) {
            (Some(v), _) if v == "failed" => Err(NodeError::fatal("agent failed")),
            (Some(v), _) => Ok(NodeOutcome::set("a", v)),
            (None, None) => Ok(NodeOutcome::Suspend {
                interrupt: Interrupt::new("agent", json!(null)),
                update: State::new(),
                scratch: Some(json!("session")),
            }),
            (None, Some(_)) => Err(NodeError::fatal("stale scratch")),
        }
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", agent, to("END"))));
    waiting(b.start().await);
    assert_eq!(failed(b.resume("a", "failed").await), "a: agent failed");
    assert_eq!(waiting(b.retry().await), ["a"]);
    assert_eq!(completed(b.resume("a", "done").await), json!({"a": "done"}));
}

#[tokio::test]
async fn retry_keeps_the_siblings_of_a_failed_branch() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["bad", "slow", "quick"]))
            .task(
                "bad",
                {
                    let inner = fails_before(2, |e| NodeError::Fatal(e.into()));
                    step(move |ctx| {
                        let inner = inner.clone();
                        async move {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            inner.run(ctx).await
                        }
                    })
                },
                to("j"),
            )
            .task("slow", slow(30), to("j"))
            .task("quick", count(), to("j"))
            .join("j", to("END")),
    ));
    assert_eq!(failed(b.start().await), "bad: boom");
    let state = completed(b.retry().await);
    assert_eq!(state, json!({"f": 1, "bad": 1, "slow": 1, "quick": 1, "j": 1}));
    assert_eq!(b.journal.count("start quick 1.1"), 1);
}

#[tokio::test]
async fn restart_from_goes_back_to_the_state_the_step_started_with() {
    let b = Bench::new(graph(
        "a",
        Graph::builder().task("a", count(), to("b")).task("b", count(), to("c")).task("c", count(), to("END")),
    ));
    b.start().await;
    let state = b.store.load_entry(RUN, "b").await.unwrap().unwrap();
    let used = b.checkpoint().await.next_id;
    assert_eq!(completed(b.restart("b", state).await), json!({"a": 1, "b": 1, "c": 1}));
    assert_eq!(b.checkpoint().await.visits.get("a"), None);
    assert!(b.checkpoint().await.next_id > used, "visits are not confused with earlier ones");
    let state = State::from_iter([("c".to_owned(), json!(5))]);
    assert_eq!(completed(b.restart("c", state).await), json!({"c": 6}));
}

#[tokio::test]
async fn a_recorded_failure_survives_only_a_loop_back_or_a_tolerant_fan_in() {
    // Loops back to itself until it works.
    let node = step(|ctx: NodeContext| async move {
        let NodeOutcome::Done(update) = bump(&ctx) else { unreachable!() };
        Ok(if ctx.visit < 3 { NodeOutcome::Failed { update, error: "boom".into() } } else { NodeOutcome::Done(update) })
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", node, until("a", 3, "a", "END"))));
    assert_eq!(completed(b.start().await), json!({"a": 3}));
    assert!(b.checkpoint().await.tolerated.is_empty());

    // A normal step, or the end, does not follow; the route is not taken.
    for next in ["b", "END"] {
        let edges = router(&[next], move |_| Ok(route(next)));
        let b = Bench::new(graph("a", Graph::builder().task("a", failing(), edges).task("b", count(), to("END"))));
        assert_eq!(failed(b.start().await), "a: boom");
        assert_eq!(b.journal.lines(), ["start a 1.1", "finish a Failed(\"boom\")"]);
    }

    for (policy, survives) in [(JoinPolicy::Tolerant, true), (JoinPolicy::AllSucceed, false)] {
        let b = Bench::new(graph(
            "f",
            Graph::builder()
                .task("f", count(), fan(&["bad", "ok"]))
                .task("bad", failing(), to("j"))
                .task("ok", slow(5), to("j"))
                .kind("j", NodeKind::Join(policy), to("END")),
        ));
        let progress = b.start().await;
        if survives {
            assert_eq!(completed(progress), json!({"f": 1, "ok": 1, "j": 1}));
        } else {
            assert_eq!(failed(progress), "bad: boom");
        }
    }
}

#[tokio::test]
async fn a_step_run_again_ends_at_the_fan_in_that_went_on_without_it() {
    for kind in [NodeKind::Join(JoinPolicy::Tolerant), NodeKind::FirstWins] {
        let late = step(|ctx: NodeContext| async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(if ctx.visit < 2 {
                NodeOutcome::Failed { update: State::new(), error: "boom".into() }
            } else {
                bump(&ctx)
            })
        });
        let b = Bench::new(graph(
            "f",
            Graph::builder()
                .task("f", count(), fan(&["ok", "late"]))
                .task("ok", count(), to("in"))
                .task("late", late, to("in"))
                .kind("in", kind, to("tail"))
                .task("tail", count(), to("END")),
        ));
        assert_eq!(completed(b.start().await), json!({"f": 1, "ok": 1, "in": 1, "tail": 1}));
        let mut checkpoint = b.checkpoint().await;
        assert_eq!(checkpoint.tolerated["late"].error, "boom");
        checkpoint.run_again("late");
        checkpoint.seq += 1;
        b.store.commit(&checkpoint).await.unwrap();
        let state = completed(b.run(Command::Recover).await);
        assert_eq!(state, json!({"f": 1, "ok": 1, "late": 1, "in": 1, "tail": 1}), "{kind:?}");
        assert!(b.checkpoint().await.tolerated.is_empty());
    }
}

#[tokio::test]
async fn a_soft_failure_carries_on() {
    let soft = step(|_| async {
        Ok(NodeOutcome::SoftFailed { update: State::from_iter([("a".to_owned(), json!(null))]), error: "meh".into() })
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", soft, to("b")).task("b", count(), to("END"))));
    assert_eq!(completed(b.start().await), json!({"a": null, "b": 1}));
    assert_eq!(b.journal.count("finish a SoftFailed(\"meh\")"), 1);
}

#[tokio::test]
async fn a_panicking_step_fails_the_run() {
    let b = Bench::new(graph("a", Graph::builder().task("a", step(|_| async { panic!("index {}", 7) }), to("END"))));
    assert_eq!(failed(b.start().await), "a: step crashed: index 7");
}

#[tokio::test]
async fn cancel_run_ends_the_run_for_good() {
    let gone = step(|_| async { Err(NodeError::CancelRun("PR closed".into())) });
    let b = Bench::new(graph(
        "f",
        Graph::builder().task("f", count(), fan(&["gone", "person"])).task("gone", gone, to("END")).task(
            "person",
            ask(),
            to("END"),
        ),
    ));
    let cancelled =
        Progress::Cancelled { reason: "PR closed".into(), state: State::from_iter([("f".into(), json!(1))]) };
    assert_eq!(b.start().await, cancelled);
    assert_eq!(b.journal.lines().last().unwrap(), "cancelled gone PR closed");
    // A process that died before it reported this learns it again.
    assert_eq!(b.run(Command::Recover).await, cancelled);
    assert!(!b.mend().await);
}
