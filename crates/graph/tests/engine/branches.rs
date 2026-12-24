use carrier_graph::{Graph, NodeKind};
use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn a_join_waits_for_branches_of_uneven_depth_and_runs_once() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "b"]))
            .task("a", count(), to("j"))
            .task("b", slow(5), to("c"))
            .task("c", slow(5), to("j"))
            .join("j", to("END")),
    ));
    assert_eq!(completed(b.start().await), json!({"f": 1, "a": 1, "b": 1, "c": 1, "j": 1}));
    assert_eq!(b.journal.count("start j 1.1"), 1);
    assert_eq!(b.journal.lines().last().unwrap(), "finish j Done");
}

#[tokio::test]
async fn nested_fan_outs_share_one_join_or_have_their_own() {
    for inner in ["j", "k"] {
        let b = Bench::new(graph(
            "f",
            Graph::builder()
                .task("f", count(), fan(&["a", "g"]))
                .task("a", count(), to("j"))
                .task("g", count(), fan(&["x", "y"]))
                .task("x", count(), to(inner))
                .task("y", slow(10), to(inner))
                .join("k", to("j"))
                .join("j", to("END")),
        ));
        let state = completed(b.start().await);
        assert_eq!(state["j"], 1, "inner join {inner}");
        assert_eq!(state.get("k").is_some(), inner == "k");
    }
}

/// Everything in a loop makes every node reachable from every other one, so
/// plain reachability would deadlock here or release a join too early.
#[tokio::test]
async fn nested_joins_inside_a_loop_run_once_per_pass() {
    for (quick, late) in [(0, 10), (10, 0)] {
        let b = Bench::new(graph(
            "f",
            Graph::builder()
                .task("f", count(), fan(&["a", "g"]))
                .task("a", slow(quick), to("j"))
                .task("g", count(), fan(&["x", "y"]))
                .task("x", count(), to("k"))
                .task("y", slow(late), to("k"))
                .join("k", to("j"))
                .join("j", until("j", 3, "f", "END")),
        ));
        assert_eq!(completed(b.start().await), json!({"f": 3, "a": 3, "g": 3, "x": 3, "y": 3, "k": 3, "j": 3}));
    }
}

/// The inner join must not wait for a branch that waits for a person: that
/// branch can only come back through the outer join.
#[tokio::test]
async fn an_inner_join_does_not_wait_for_an_unrelated_suspended_branch() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["person", "g"]))
            .task("person", ask(), to("j"))
            .task("g", count(), fan(&["x", "y"]))
            .task("x", count(), to("k"))
            .task("y", count(), to("k"))
            .join("k", to("j"))
            .join("j", until("j", 2, "f", "END")),
    ));
    assert_eq!(waiting(b.start().await), ["person"]);
    assert_eq!(b.checkpoint().await.state["k"], 1);
    assert_eq!(waiting(b.resume("person", true).await), ["person"]);
    assert_eq!(b.checkpoint().await.state["k"], 2);
    assert_eq!(completed(b.resume("person", true).await)["j"], 2);
}

#[tokio::test]
async fn a_loop_inside_one_branch_holds_the_join() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "b"]))
            .task("a", count(), to("j"))
            .task("b", count(), until("b", 4, "b", "j"))
            .join("j", to("END")),
    ));
    assert_eq!(completed(b.start().await), json!({"f": 1, "a": 1, "b": 4, "j": 1}));
}

/// One branch goes back through the fan-out by itself: the join still waits.
#[tokio::test]
async fn a_branch_that_re_enters_its_own_fan_out_holds_the_join() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "b"]))
            .task("a", slow(5), until("a", 2, "again", "j"))
            .task("again", slow(5), to("f"))
            .task("b", count(), to("j"))
            .join("j", to("END")),
    ));
    let state = completed(b.start().await);
    assert_eq!((&state["f"], &state["b"], &state["j"]), (&json!(2), &json!(2), &json!(1)));
}

#[tokio::test]
async fn a_join_that_fans_out_again_is_its_own_loop() {
    let b = Bench::new(graph(
        "j",
        Graph::builder()
            .join("j", fan(&["a", "g"]))
            .task("a", count(), until("a", 3, "j", "END"))
            .task("g", count(), fan(&["x", "y"]))
            .task("x", count(), to("k"))
            .task("y", slow(5), to("k"))
            .join("k", until("k", 3, "j", "END")),
    ));
    assert_eq!(completed(b.start().await)["j"], 3);
}

#[tokio::test]
async fn a_branch_that_ends_does_not_hold_the_join() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "b", "END"]))
            .task("a", count(), to("END"))
            .task("b", count(), to("j"))
            .join("j", to("END")),
    ));
    assert_eq!(completed(b.start().await), json!({"f": 1, "a": 1, "b": 1, "j": 1}));
}

#[tokio::test]
async fn a_target_listed_twice_starts_once() {
    let b = Bench::new(graph(
        "f",
        Graph::builder().task("f", count(), fan(&["a", "a", "END", "END"])).task("a", count(), to("j")).kind(
            "j",
            NodeKind::FirstWins,
            to("END"),
        ),
    ));
    assert_eq!(completed(b.start().await), json!({"f": 1, "a": 1, "j": 1}));
    assert_eq!(b.journal.count("start a 1.1"), 1);
    assert_eq!(b.journal.count("start a 2.1"), 0);
}

#[tokio::test]
async fn a_crossed_fan_in_runs_each_join_once() {
    let b = Bench::new(graph(
        "f",
        Graph::builder()
            .task("f", count(), fan(&["a", "b"]))
            .task("a", count(), fan(&["j", "k"]))
            .task("b", slow(5), fan(&["j", "k"]))
            .join("j", to("end"))
            .join("k", to("end"))
            .join("end", to("END")),
    ));
    assert_eq!(completed(b.start().await), json!({"f": 1, "a": 1, "b": 1, "j": 1, "k": 1, "end": 1}));
}
