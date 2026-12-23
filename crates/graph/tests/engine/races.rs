use carrier_graph::{Command, Graph, GraphBuilder, NodeContext, NodeError, NodeKind, NodeOutcome};
use serde_json::json;

use crate::support::*;

/// `f` races `quick` against `late`; the winner goes on to `tail`.
fn race(quick: std::sync::Arc<dyn carrier_graph::Node>, late: std::sync::Arc<dyn carrier_graph::Node>) -> GraphBuilder {
    Graph::builder()
        .task("f", count(), fan(&["quick", "late"]))
        .task("quick", quick, to("w"))
        .task("late", late, to("w"))
        .kind("w", NodeKind::FirstWins, to("tail"))
}

#[tokio::test]
async fn one_branch_wins_and_the_late_one_is_discarded() {
    // The tail is long over when the loser arrives, and the other way round.
    for tail in [0, 20] {
        let b = Bench::new(graph("f", race(count(), slow(10)).task("tail", slow(tail), to("END"))));
        assert_eq!(completed(b.start().await), json!({"f": 1, "quick": 1, "late": 1, "w": 1, "tail": 1}));
        assert_eq!(b.journal.count("superseded w"), 1);
    }
}

#[tokio::test]
async fn branches_arriving_together_have_one_winner() {
    let b = Bench::new(graph(
        "f",
        Graph::builder().task("f", count(), fan(&["w", "x"])).task("x", count(), to("w")).kind(
            "w",
            NodeKind::FirstWins,
            to("END"),
        ),
    ));
    assert_eq!(completed(b.start().await)["w"], 1);
}

#[tokio::test]
async fn a_late_recorded_failure_is_discarded() {
    let late = step(|_| async {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        Ok(NodeOutcome::Failed { update: Default::default(), error: "too late".into() })
    });
    let b = Bench::new(graph("f", race(count(), late).task("tail", count(), to("END"))));
    assert_eq!(completed(b.start().await)["tail"], 1);
    assert_eq!(b.journal.count("finish late Failed(\"too late\")"), 1);
}

#[tokio::test]
async fn a_failure_before_a_winner_fails_the_run_and_can_be_retried() {
    let flaky = step(|ctx: NodeContext| async move {
        if ctx.state.contains_key("fixed") {
            Ok(bump(&ctx))
        } else {
            Err(NodeError::fatal("boom"))
        }
    });
    let b = Bench::new(graph("f", race(flaky, slow(20)).task("tail", count(), to("END"))));
    assert_eq!(failed(b.start().await), "quick: boom");

    let mut checkpoint = b.checkpoint().await;
    checkpoint.state.insert("fixed".into(), json!(true));
    checkpoint.seq += 1;
    carrier_graph::Checkpointer::commit(&*b.store, &checkpoint).await.unwrap();
    let state = completed(b.run(Command::Retry).await);
    assert_eq!((&state["w"], &state["tail"]), (&json!(1), &json!(1)));
}

#[tokio::test]
async fn a_failed_winner_is_not_beaten_by_itself_on_retry() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "b"]))
            .task("a", count(), to("w"))
            .task("b", ask(), to("w"))
            .node(
                "w",
                carrier_graph::NodeSpec {
                    kind: NodeKind::FirstWins,
                    ..carrier_graph::NodeSpec::task(count(), router(&["END"], |_| Err(NodeError::fatal("no route"))))
                },
            ),
    ));
    assert_eq!(failed(b.start().await), "w: no route");
    // Retried, the winner runs again instead of finding the race decided.
    assert_eq!(failed(b.run(Command::Retry).await), "w: no route");
    assert_eq!(b.checkpoint().await.state["w"], 2);
}

/// The loser of the first pass is still running when the winner loops back.
#[tokio::test]
async fn every_pass_through_the_fan_out_is_a_new_race() {
    for late in [0, 8, 40] {
        let b = Bench::new(graph("f", race(count(), slow(late)).task("tail", slow(5), until("tail", 3, "f", "END"))));
        let state = completed(b.start().await);
        assert_eq!((&state["w"], &state["tail"]), (&json!(3), &json!(3)), "late branch takes {late} ms");
        assert_eq!(b.journal.count("superseded w"), 3);
    }
}

/// A join behind the race waits for branches that go around it, not for losers.
#[tokio::test]
async fn a_join_after_a_race_runs_once_and_ignores_the_loser() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["g", "side"]))
            .task("side", slow(5), to("j"))
            .task("g", count(), fan(&["quick", "person"]))
            .task("quick", count(), to("w"))
            .task("person", ask(), to("w"))
            .kind("w", NodeKind::FirstWins, to("j"))
            .join("j", to("END")),
    ));
    // `person` still waits, but `j` is through.
    assert_eq!(waiting(b.start().await), ["person"]);
    assert_eq!(b.checkpoint().await.state["j"], 1);
    let state = completed(b.resume("person", true).await);
    assert_eq!((&state["w"], &state["j"], &state["side"]), (&json!(1), &json!(1), &json!(1)));
}
