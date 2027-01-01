use std::time::Duration;

use carrier_graph::{
    BuildError, Command, FixedRouter, Graph, NodeError, NodeOutcome, NodeSpec, Progress, Route, State,
};
use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn linear_run_emits_events_in_order() {
    let b = Bench::new(graph("a", Graph::builder().task("a", count(), to("b")).task("b", count(), to("END"))));
    assert_eq!(completed(b.start().await), json!({"a": 1, "b": 1}));
    assert_eq!(b.journal.lines(), ["start a 1.1", "finish a Done", "start b 1.1", "finish b Done"]);
}

#[tokio::test]
async fn an_empty_graph_completes() {
    let b = Bench::new(Graph::builder().build(None).unwrap());
    let state = State::from_iter([("x".to_owned(), json!(1))]);
    assert_eq!(completed(b.run(Command::Start(state)).await), json!({"x": 1}));
}

#[tokio::test]
async fn a_router_sees_the_update_and_picks_one_target() {
    let edges = router(&["low", "high"], |s| Ok(route(if number(s, "score") > 4 { "high" } else { "low" })));
    let b = Bench::new(graph(
        "score",
        Graph::builder()
            .task("score", step(|_| async { Ok(NodeOutcome::set("score", 7)) }), edges)
            .task("low", count(), to("END"))
            .task("high", count(), to("END")),
    ));
    assert_eq!(completed(b.start().await), json!({"score": 7, "high": 1}));
    assert!(b.journal.lines().contains(&"route score Node(\"high\") to high".to_owned()));
}

#[tokio::test]
async fn a_router_without_a_match_fails_the_step() {
    let edges = router(&["b"], |_| Err(NodeError::fatal("no route matched")));
    let b = Bench::new(graph("a", Graph::builder().task("a", count(), edges).task("b", count(), to("END"))));
    assert_eq!(failed(b.start().await), "a: no route matched");
}

#[tokio::test]
async fn a_route_to_an_undeclared_node_fails_instead_of_hanging() {
    let edges = router(&["b"], |_| Ok(route("ghost")));
    let b = Bench::new(graph("a", Graph::builder().task("a", count(), edges).task("b", count(), to("END"))));
    assert!(failed(b.start().await).contains("not one of its routes"));
}

#[tokio::test]
async fn a_step_removed_from_the_graph_fails_the_run() {
    let b = Bench::new(graph("a", Graph::builder().task("a", ask(), to("END"))));
    assert_eq!(waiting(b.start().await), ["a"]);
    let edited = graph("b", Graph::builder().task("b", count(), to("END")));
    let b = Bench::with_store(edited, b.store.clone(), b.store.clone());
    assert_eq!(failed(b.resume("a", 1).await), "a: step 'a' is no longer part of the workflow");
}

#[tokio::test]
async fn max_visits_ends_a_loop() {
    let spec = NodeSpec { max_visits: Some(3), ..NodeSpec::task(count(), to("a")) };
    let b = Bench::new(graph("a", Graph::builder().node("a", spec)));
    assert_eq!(failed(b.start().await), "a: step 'a' exceeded max_loops=3");
    assert_eq!(b.checkpoint().await.state["a"], 3);
    assert_eq!(b.journal.lines().iter().filter(|l| l.starts_with("start")).count(), 3);
    // A retry grants the loop its visits again.
    assert_eq!(failed(b.retry().await), "a: step 'a' exceeded max_loops=3");
    assert_eq!(b.checkpoint().await.state["a"], 6);
}

#[tokio::test]
async fn an_answer_can_grant_the_loop_its_visits_again() {
    for grants_visits in [true, false] {
        let work = NodeSpec { max_visits: Some(1), ..NodeSpec::task(count(), to("ask")) };
        let ask = NodeSpec { grants_visits, ..NodeSpec::task(ask(), to("work")) };
        let b = Bench::new(graph("work", Graph::builder().node("work", work).node("ask", ask)));
        assert_eq!(waiting(b.start().await), ["ask"]);
        let answered = b.resume("ask", 1).await;
        if grants_visits {
            assert_eq!(waiting(answered), ["ask"]);
            assert_eq!(waiting(b.resume("ask", 1).await), ["ask"]);
        } else {
            assert_eq!(failed(answered), "work: step 'work' exceeded max_loops=1");
        }
    }
}

#[tokio::test]
async fn skipped_steps_are_not_counted() {
    let skipped = NodeSpec {
        max_visits: Some(1),
        ..NodeSpec::task(step(|_| async { Ok(NodeOutcome::Skipped) }), until("a", 4, "a", "END"))
    };
    let b = Bench::new(graph("a", Graph::builder().task("a", count(), to("s")).node("s", skipped)));
    assert_eq!(completed(b.start().await), json!({"a": 4}));
    assert_eq!(b.checkpoint().await.visits["s"], 0);
}

#[tokio::test]
async fn an_unlimited_route_delay_does_not_overflow() {
    let forever = Route { delay: Some(Duration::MAX), ..route("b") };
    let edges = carrier_graph::Edges::Conditional {
        router: std::sync::Arc::new(FixedRouter(forever)),
        targets: vec![target("b")],
    };
    let b = Bench::new(graph("a", Graph::builder().task("a", count(), edges).task("b", count(), to("END"))));
    let (handle, inbox) = carrier_graph::control();
    let run = b.engine.execute(RUN, Command::Start(State::new()), inbox);
    let stop = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle.stop();
    };
    assert_eq!(tokio::join!(run, stop).0.unwrap(), Progress::Stopped);
}

#[test]
fn a_broken_graph_is_refused() {
    let cases = [
        (
            Graph::builder().task("a", count(), to("x")),
            "a",
            BuildError::UnknownTarget { from: "a".into(), to: "x".into() },
        ),
        (Graph::builder().task("a", count(), to("END")), "b", BuildError::UnknownEntry("b".into())),
        (Graph::builder().task("a", count(), fan(&[])), "a", BuildError::EmptyFanOut("a".into())),
        (
            Graph::builder().task("a", count(), to("END")).task("a", count(), to("END")),
            "a",
            BuildError::Duplicate("a".into()),
        ),
    ];
    for (builder, entry, expected) in cases {
        assert_eq!(builder.build(Some(entry)).err(), Some(expected));
    }
}
