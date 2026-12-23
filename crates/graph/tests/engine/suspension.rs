use carrier_graph::{Command, EngineError, Graph, Interrupt, NodeContext, NodeOutcome, State};
use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn a_cold_resume_delivers_value_and_scratch() {
    let node = step(|ctx: NodeContext| async move {
        Ok(match ctx.resume {
            None => NodeOutcome::Suspend {
                interrupt: Interrupt::new("agent", json!({"url": "u"})),
                update: State::from_iter([("asked".to_owned(), json!(true))]),
                scratch: Some(json!("session-1")),
            },
            Some(value) => NodeOutcome::set("got", json!([value, ctx.scratch, ctx.visit, ctx.recovered])),
        })
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", node, to("END"))));
    assert_eq!(waiting(b.start().await), ["a"]);
    assert_eq!(b.checkpoint().await.state["asked"], true);
    // Looking again changes nothing.
    assert_eq!(waiting(b.run(Command::Recover).await), ["a"]);
    let state = completed(b.resume("a", "yes").await);
    assert_eq!(state["got"], json!(["yes", "session-1", 1, false]));
    assert_eq!(b.journal.lines(), ["start a 1.1", "suspend a agent", "resume a", "start a 1.1", "finish a Done"]);
}

#[tokio::test]
async fn a_step_may_suspend_again_after_a_resume() {
    let node = step(|ctx: NodeContext| async move {
        let mut got = ctx.scratch.and_then(|s| s.as_array().cloned()).unwrap_or_default();
        got.extend(ctx.resume);
        Ok(if got.len() < 3 {
            let interrupt = Interrupt::new("ask", json!(got.len()));
            NodeOutcome::Suspend { interrupt, update: State::new(), scratch: Some(json!(got)) }
        } else {
            NodeOutcome::set("got", got)
        })
    });
    let b = Bench::new(graph("a", Graph::builder().task("a", node, to("END"))));
    waiting(b.start().await);
    waiting(b.resume("a", 1).await);
    waiting(b.resume("a", 2).await);
    assert_eq!(completed(b.resume("a", 3).await), json!({"got": [1, 2, 3]}));
}

#[tokio::test]
async fn two_suspended_branches_resume_in_either_order() {
    for (first, second) in [("a", "b"), ("b", "a")] {
        let b = Bench::new(graph(
            "f",
            Graph::builder()
                .task("f", count(), fan(&["a", "b"]))
                .task("a", ask(), to("j"))
                .task("b", ask(), to("j"))
                .join("j", to("END")),
        ));
        let mut nodes = waiting(b.start().await);
        nodes.sort();
        assert_eq!(nodes, ["a", "b"]);
        assert_eq!(waiting(b.resume(first, first).await), [second]);
        let state = completed(b.resume(second, second).await);
        assert_eq!(state, json!({"f": 1, "a": "a", "b": "b", "j": 1}));
    }
}

#[tokio::test]
async fn resuming_what_does_not_wait_is_an_error() {
    let b = Bench::new(graph("a", Graph::builder().task("a", ask(), to("b")).task("b", count(), to("END"))));
    let resume = |node: &str| Command::Resume { node: node.into(), value: json!(1) };
    assert!(matches!(b.try_run(resume("a")).await, Err(EngineError::UnknownRun(_))));
    b.start().await;
    assert!(matches!(b.try_run(resume("b")).await, Err(EngineError::NotWaiting { .. })));
    completed(b.resume("a", 1).await);
    assert!(matches!(b.try_run(resume("a")).await, Err(EngineError::NotWaiting { .. })));
}

/// The answer of a person is kept although another branch failed the run.
#[tokio::test]
async fn an_answer_given_to_a_failed_run_is_used_by_the_retry() {
    let flaky = step(|ctx: NodeContext| async move {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        if ctx.state.contains_key("fixed") {
            Ok(bump(&ctx))
        } else {
            Ok(NodeOutcome::Failed { update: State::from_iter([("fixed".to_owned(), json!(1))]), error: "boom".into() })
        }
    });
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["person", "bad"]))
            .task("person", ask(), to("j"))
            .task("bad", flaky, to("j"))
            .join("j", to("END")),
    ));
    assert_eq!(failed(b.start().await), "bad: boom");
    assert_eq!(failed(b.resume("person", "ok").await), "bad: boom");
    let state = completed(b.run(Command::Retry).await);
    assert_eq!((&state["person"], &state["j"]), (&json!("ok"), &json!(1)));
}
