use std::collections::BTreeSet;

use carrier_graph::{Checkpoint, Graph, Passage, State, TokenStatus};

use crate::support::*;

/// `entry` fans out to `a` and `b`, which meet at `j`; `tail` may go back.
fn graph() -> Graph {
    Graph::builder()
        .task("entry", count(), fan(&["a", "b"]))
        .task("a", count(), to("a2"))
        .task("a2", count(), to("j"))
        .task("b", count(), to("j"))
        .join("j", to("tail"))
        .task("tail", count(), until("tail", 2, "a", "END"))
        .build(Some("entry"))
        .unwrap()
}

/// Where a run stands after `journal` ("x" started, "x>y" went on to y), and
/// whether the step there had begun.
fn stands(journal: &str, done: &str) -> Vec<(String, bool)> {
    let passage = |entry: &'static str| match entry.split_once('>') {
        Some((from, to)) => Passage::Routed { from, to },
        None => Passage::Started(entry),
    };
    let journal: Vec<Passage<'_>> = journal.to_owned().leak().split_whitespace().map(passage).collect();
    let done: BTreeSet<&str> = done.split_whitespace().collect();
    let run = Checkpoint::replayed(RUN, &graph(), State::new(), &journal, &done);
    assert!(run.tokens.iter().all(|t| t.status == TokenStatus::Ready && t.admitted == t.recovered));
    let linked = run.tokens.iter().filter(|t| !t.forks.is_empty()).count();
    assert_eq!(linked, if run.tokens.len() > 1 { run.tokens.len() } else { 0 }, "siblings know each other");
    let mut found: Vec<_> = run.tokens.into_iter().map(|t| (t.node, t.recovered)).collect();
    found.sort();
    found
}

#[test]
fn a_journal_tells_where_the_branches_stand() {
    for (journal, done, expected) in [
        ("", "", &[("entry", false)][..]),
        ("entry", "", &[("entry", true)]),
        ("entry", "entry", &[("a", false), ("b", false)]),
        ("entry a b", "entry a", &[("a2", false), ("b", true)]),
        ("entry a b a2", "entry a b", &[("a2", true), ("j", false)]),
        ("entry a b a2 j", "entry a a2 b", &[("j", true)]),
        ("entry a b a2 j tail tail>END", "entry a a2 b j tail", &[]),
        // The way on was not decided yet.
        ("entry a b a2 j tail", "entry a a2 b j tail", &[("tail", true)]),
        ("entry a b a2 j tail tail>a", "entry a a2 b j tail", &[("a", false)]),
        ("entry a b a2 j tail tail>a a a2", "entry a b j tail", &[("a2", true)]),
        // Begun again after a restart of the server.
        ("entry a b a b", "entry", &[("a", true), ("b", true)]),
        // Restarted by hand at a step of the past, and at a branch.
        ("entry a b a2 j tail tail>END a2", "entry a b", &[("a2", true)]),
        ("entry a b a2 j tail tail>END b a", "entry b", &[("a", true), ("j", false)]),
        ("entry gone", "entry", &[("a", false), ("b", false)]),
    ] {
        let expected: Vec<_> = expected.iter().map(|(node, begun)| ((*node).to_owned(), *begun)).collect();
        assert_eq!(stands(journal, done), expected, "{journal}");
    }
}
