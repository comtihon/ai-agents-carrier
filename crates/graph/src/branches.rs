//! How the branches of a run split, meet and race. Pure bookkeeping on the
//! tokens of a [`Checkpoint`]; nothing here starts a step.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};

use crate::{Checkpoint, Fork, Graph, LostRace, NodeKind, Target, Token, TokenStatus, Tolerated};

impl Checkpoint {
    /// Another branch can still arrive at the join `token` stands at.
    pub(crate) fn join_blocked(&self, graph: &Graph, token: &Token) -> bool {
        self.tokens.iter().any(|other| {
            if other.id == token.id || other.forks.is_disjoint(&token.forks) {
                return false;
            }
            if other.node == token.node {
                // One that sleeps in the step itself has passed the join.
                return !other.admitted && matches!(other.status, TokenStatus::Delayed { .. });
            }
            let mut barriers = later_joins(graph, token, other);
            barriers.extend(other.lost.iter().map(|race| race.fan_in.as_str()));
            graph.reachable(&other.node, &barriers).contains(token.node.as_str())
        })
    }

    /// Merge the branches waiting at the same join into token `id`. One that
    /// began the step keeps its token: it holds a scratch or a resume value.
    pub(crate) fn absorb_siblings(&mut self, id: u64) {
        let Some(mut merged) = self.token(id).cloned() else { return };
        self.tokens.retain(|other| {
            let sibling = other.id != id
                && other.node == merged.node
                && other.status == TokenStatus::Ready
                && !other.admitted
                && !other.forks.is_disjoint(&merged.forks);
            if sibling {
                merged.forks.extend(other.forks.iter().cloned());
                merged.lost.retain(|race| other.lost.contains(race));
            }
            !sibling
        });
        if let Some(token) = self.token_mut(id) {
            *token = merged;
        }
        self.prune_forks();
    }

    /// Token `id` is the first at its fan-in: every sibling branch loses there.
    pub(crate) fn win_race(&mut self, id: u64) {
        let Some(winner) = self.token(id).cloned() else { return };
        for other in self.tokens.iter_mut().filter(|t| t.id != id) {
            if let Some(outermost) = other.forks.intersection(&winner.forks).next() {
                let race = LostRace { fan_in: winner.node.clone(), fan_out: outermost.node.clone() };
                other.lost.insert(race);
            }
        }
    }

    /// Whether another branch already carried the run past `fan_in`.
    pub(crate) fn lost_race(&self, id: u64, fan_in: &str) -> bool {
        self.token(id).is_some_and(|t| t.lost.iter().any(|race| race.fan_in == fan_in))
    }

    /// Remember that the step of token `id` failed and the run goes on at the
    /// fan-ins `targets`.
    pub(crate) fn tolerate(&mut self, id: u64, targets: &[Target], error: String) {
        let Some(token) = self.token(id) else { return };
        let (node, mut lost) = (token.node.clone(), token.lost.clone());
        let fan_out = token.forks.last().map(|fork| fork.node.clone()).unwrap_or_default();
        for target in targets {
            let Target::Node(fan_in) = target else { continue };
            if !lost.iter().any(|race| race.fan_in == *fan_in) {
                lost.insert(LostRace { fan_in: fan_in.clone(), fan_out: fan_out.clone() });
            }
        }
        self.tolerated.insert(node, Tolerated { error, lost });
    }

    pub(crate) fn remove(&mut self, id: u64) {
        self.tokens.retain(|t| t.id != id);
        self.prune_forks();
    }

    /// Replace token `id` by one token at each of `targets`.
    pub(crate) fn proceed(&mut self, id: u64, targets: &[Target], starts_at: Option<DateTime<Utc>>) {
        let Some(from) = self.token(id).cloned() else { return };
        let Token { node, mut forks, mut lost, .. } = from;
        if targets.len() > 1 {
            lost.retain(|race| race.fan_out != node);
            forks.insert(Fork { id: self.fresh_id(), node });
        }
        self.tokens.retain(|t| t.id != id);
        for target in targets {
            let Target::Node(next) = target else { continue };
            let token = self.spawn(next);
            token.forks = forks.clone();
            token.lost = lost.clone();
            if let Some(until) = starts_at {
                token.status = TokenStatus::Delayed { until };
            }
        }
        self.prune_forks();
    }

    /// Forget fan-outs with a single branch left: there is nothing to join.
    fn prune_forks(&mut self) {
        let mut branches = HashMap::<u64, u32>::new();
        for fork in self.tokens.iter().flat_map(|t| &t.forks) {
            *branches.entry(fork.id).or_default() += 1;
        }
        for token in &mut self.tokens {
            token.forks.retain(|fork| branches.get(&fork.id).is_some_and(|n| *n > 1));
        }
    }
}

/// Joins that come after the one `token` stands at and before the fan-out it
/// shares with `other` is entered again. A branch on its way to one of them
/// would wait there for `token`, so it cannot come back to this join first.
fn later_joins<'g>(graph: &'g Graph, token: &'g Token, other: &Token) -> BTreeSet<&'g str> {
    let shared = token.forks.intersection(&other.forks).map(|fork| fork.node.as_str()).collect();
    let mut later = graph.reachable(&token.node, &shared);
    later.retain(|id| *id != token.node && graph.node(id).is_some_and(|spec| matches!(spec.kind, NodeKind::Join(_))));
    later
}
