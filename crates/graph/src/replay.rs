//! Where a run stands, found from the journal of the steps it went through.
//! For runs another engine began, which have no checkpoint.

use std::collections::BTreeSet;

use crate::{Checkpoint, Edges, Graph, NodeKind, State, Target, TokenStatus};

/// One entry of a journal, oldest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Passage<'a> {
    Started(&'a str),
    /// The way a step with several ways on has taken.
    Routed {
        from: &'a str,
        to: &'a str,
    },
}

impl Checkpoint {
    /// The branches of a run after `journal`. A step that started and is not in
    /// `done` was cut off and starts again; one in `done` is left behind.
    pub fn replayed(run_id: &str, graph: &Graph, state: State, journal: &[Passage<'_>], done: &BTreeSet<&str>) -> Self {
        let mut run = Self::at(run_id, graph.entry(), state);
        for passage in journal {
            match *passage {
                Passage::Started(node) => run.replay_start(graph, node),
                Passage::Routed { from, to } => {
                    if let Some(id) = run.started_at(from) {
                        run.proceed(id, &[target(graph, to)], None);
                    }
                }
            }
        }
        let left: Vec<(u64, String)> = run
            .tokens
            .iter()
            .filter(|t| t.status == TokenStatus::Running && done.contains(t.node.as_str()))
            .map(|t| (t.id, t.node.clone()))
            .collect();
        for (id, node) in left {
            if let Some(targets) = fixed_targets(graph, &node) {
                run.proceed(id, targets, None);
            }
        }
        run.interrupt_running();
        run
    }

    fn replay_start(&mut self, graph: &Graph, node: &str) {
        if graph.node(node).is_none() {
            return;
        }
        if self.expected_at(node).is_none() {
            let before: Vec<(u64, String)> = self
                .tokens
                .iter()
                .filter(|t| t.status == TokenStatus::Running && leads_to(graph, &t.node, node))
                .map(|t| (t.id, t.node.clone()))
                .collect();
            if before.is_empty() {
                if self.started_at(node).is_some() {
                    // The other engine was restarted and began the step again.
                    return;
                }
                self.replay_jump(graph, node);
            }
            for (id, from) in before {
                self.proceed(id, fixed_targets(graph, &from).unwrap_or_default(), None);
            }
        }
        let Some(id) = self.expected_at(node) else { return };
        match graph.node(node).map(|spec| spec.kind) {
            Some(NodeKind::Join(_)) => self.absorb_siblings(id),
            Some(NodeKind::FirstWins) => self.win_race(id),
            _ => {}
        }
        if let Some(token) = self.token_mut(id) {
            token.status = TokenStatus::Running;
            token.admitted = true;
        }
        self.visits.insert(node.to_owned(), 1);
    }

    /// Somebody restarted the run at `node`: nothing else goes on. Restarted
    /// behind a fan-out, all its branches do.
    fn replay_jump(&mut self, graph: &Graph, node: &str) {
        self.tokens.clear();
        match graph.fan_out_to(node) {
            Some((fan_out, targets)) => {
                let id = self.spawn(fan_out).id;
                self.proceed(id, targets, None);
            }
            None => {
                self.spawn(node);
            }
        }
    }

    fn expected_at(&self, node: &str) -> Option<u64> {
        self.tokens.iter().find(|t| t.node == node && t.status == TokenStatus::Ready).map(|t| t.id)
    }

    fn started_at(&self, node: &str) -> Option<u64> {
        self.tokens.iter().find(|t| t.node == node && t.status == TokenStatus::Running).map(|t| t.id)
    }
}

fn target(graph: &Graph, id: &str) -> Target {
    graph.node(id).map_or(Target::End, |_| Target::node(id))
}

/// Where the run goes after `node` whatever its state; `None` if that depends.
fn fixed_targets<'g>(graph: &'g Graph, node: &str) -> Option<&'g [Target]> {
    let edges = &graph.node(node)?.edges;
    (!matches!(edges, Edges::Conditional { .. })).then(|| edges.targets())
}

fn leads_to(graph: &Graph, from: &str, to: &str) -> bool {
    fixed_targets(graph, from).unwrap_or_default().iter().any(|t| matches!(t, Target::Node(id) if id == to))
}
