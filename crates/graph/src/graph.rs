use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::{Node, NodeError, State};

/// Where an edge leads: a node, or the end of the branch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    Node(String),
    End,
}

impl Target {
    pub fn node(id: impl Into<String>) -> Self {
        Self::Node(id.into())
    }
}

/// A routing decision.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub target: Target,
    /// Wait this long before the target starts. Survives restarts.
    pub delay: Option<Duration>,
    /// Why this route was taken, for the run's journal.
    pub reason: String,
}

/// Chooses the next node from the state after a step.
#[async_trait]
pub trait Router: Send + Sync {
    async fn route(&self, state: &State) -> Result<Route, NodeError>;
}

/// Always the same route; use it for an unconditional edge with a delay.
pub struct FixedRouter(pub Route);

#[async_trait]
impl Router for FixedRouter {
    async fn route(&self, _state: &State) -> Result<Route, NodeError> {
        Ok(self.0.clone())
    }
}

pub enum Edges {
    To(Target),
    /// Start every target at once, each as its own branch. A target listed
    /// twice starts once.
    FanOut(Vec<Target>),
    /// `targets` lists every destination the router may return.
    Conditional {
        router: Arc<dyn Router>,
        targets: Vec<Target>,
    },
}

impl Edges {
    pub(crate) fn targets(&self) -> &[Target] {
        match self {
            Self::To(target) => std::slice::from_ref(target),
            Self::FanOut(targets) | Self::Conditional { targets, .. } => targets,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinPolicy {
    /// A failed branch fails the join.
    AllSucceed,
    /// Carry on past failed branches.
    Tolerant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Task,
    /// Runs once, after every sibling branch that can still arrive has.
    Join(JoinPolicy),
    /// Runs for the first successful sibling branch; later ones end here.
    FirstWins,
}

/// Retries of [`NodeError::Transient`], with exponential back-off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub initial: Duration,
    pub max: Duration,
}

impl RetryPolicy {
    pub const NONE: Self = Self { max_attempts: 1, initial: Duration::ZERO, max: Duration::ZERO };

    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1));
        self.initial.saturating_mul(factor).min(self.max)
    }
}

pub struct NodeSpec {
    pub node: Arc<dyn Node>,
    pub kind: NodeKind,
    pub edges: Edges,
    /// How often the step may start in one run; `None` = unlimited.
    pub max_visits: Option<u32>,
    /// Visits of all nodes count from zero once this one succeeded after it
    /// waited: somebody outside decided that the loop goes on.
    pub grants_visits: bool,
    pub retry: RetryPolicy,
}

impl NodeSpec {
    pub fn task(node: Arc<dyn Node>, edges: Edges) -> Self {
        Self { node, kind: NodeKind::Task, edges, max_visits: None, grants_visits: false, retry: RetryPolicy::NONE }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    #[error("node '{0}' is declared twice")]
    Duplicate(String),
    #[error("node '{from}' leads to unknown node '{to}'")]
    UnknownTarget { from: String, to: String },
    #[error("entry node '{0}' does not exist")]
    UnknownEntry(String),
    #[error("node '{0}' fans out to nothing")]
    EmptyFanOut(String),
}

#[derive(Default)]
pub struct GraphBuilder {
    nodes: BTreeMap<String, NodeSpec>,
    duplicate: Option<String>,
}

impl GraphBuilder {
    #[must_use]
    pub fn node(mut self, id: impl Into<String>, spec: NodeSpec) -> Self {
        let id = id.into();
        if self.nodes.insert(id.clone(), spec).is_some() {
            self.duplicate.get_or_insert(id);
        }
        self
    }

    /// Validate the graph. `entry: None` is only right for an empty graph.
    pub fn build(mut self, entry: Option<&str>) -> Result<Graph, BuildError> {
        if let Some(id) = self.duplicate {
            return Err(BuildError::Duplicate(id));
        }
        if let Some(entry) = entry.filter(|e| !self.nodes.contains_key(*e)) {
            return Err(BuildError::UnknownEntry(entry.to_owned()));
        }
        for spec in self.nodes.values_mut() {
            if let Edges::FanOut(targets) = &mut spec.edges {
                let mut seen = HashSet::new();
                targets.retain(|target| seen.insert(target.clone()));
            }
        }
        for (id, spec) in &self.nodes {
            if matches!(&spec.edges, Edges::FanOut(targets) if targets.is_empty()) {
                return Err(BuildError::EmptyFanOut(id.clone()));
            }
            for target in spec.edges.targets() {
                if let Target::Node(to) = target {
                    if !self.nodes.contains_key(to) {
                        return Err(BuildError::UnknownTarget { from: id.clone(), to: to.clone() });
                    }
                }
            }
        }
        Ok(Graph { entry: entry.map(str::to_owned), nodes: self.nodes })
    }
}

/// A validated, immutable graph.
pub struct Graph {
    entry: Option<String>,
    nodes: BTreeMap<String, NodeSpec>,
}

impl Graph {
    pub fn builder() -> GraphBuilder {
        GraphBuilder::default()
    }

    pub fn entry(&self) -> Option<&str> {
        self.entry.as_deref()
    }

    pub fn node(&self, id: &str) -> Option<&NodeSpec> {
        self.nodes.get(id)
    }

    /// The fan-out that starts `node` as one of its branches.
    pub(crate) fn fan_out_to(&self, node: &str) -> Option<(&str, &[Target])> {
        self.nodes.iter().find_map(|(id, spec)| match &spec.edges {
            Edges::FanOut(targets) if targets.iter().any(|t| matches!(t, Target::Node(to) if to == node)) => {
                Some((id.as_str(), targets.as_slice()))
            }
            _ => None,
        })
    }

    /// The nodes a branch standing at `from` may still get to, when nothing
    /// passes the nodes in `barriers` (they are reached, but not left).
    pub(crate) fn reachable<'g>(&'g self, from: &'g str, barriers: &BTreeSet<&str>) -> BTreeSet<&'g str> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![from];
        while let Some(id) = stack.pop() {
            if barriers.contains(id) {
                continue;
            }
            for target in self.nodes.get(id).map_or(&[][..], |s| s.edges.targets()) {
                if let Target::Node(to) = target {
                    if seen.insert(to.as_str()) {
                        stack.push(to);
                    }
                }
            }
        }
        seen
    }
}
