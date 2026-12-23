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
    /// Start every target at once, each as its own branch.
    FanOut(Vec<Target>),
    /// `targets` lists every destination the router may return.
    Conditional { router: Arc<dyn Router>, targets: Vec<Target> },
}

impl Edges {
    fn targets(&self) -> &[Target] {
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
    pub retry: RetryPolicy,
}

impl NodeSpec {
    pub fn task(node: Arc<dyn Node>, edges: Edges) -> Self {
        Self { node, kind: NodeKind::Task, edges, max_visits: None, retry: RetryPolicy::NONE }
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
    pub fn build(self, entry: Option<&str>) -> Result<Graph, BuildError> {
        if let Some(id) = self.duplicate {
            return Err(BuildError::Duplicate(id));
        }
        if let Some(entry) = entry.filter(|e| !self.nodes.contains_key(*e)) {
            return Err(BuildError::UnknownEntry(entry.to_owned()));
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
        let reachable = reachability(&self.nodes);
        Ok(Graph { entry: entry.map(str::to_owned), nodes: self.nodes, reachable })
    }
}

/// For every node, the nodes a branch standing at it may still get to.
fn reachability(nodes: &BTreeMap<String, NodeSpec>) -> BTreeMap<String, BTreeSet<String>> {
    nodes
        .keys()
        .map(|start| {
            let mut seen = BTreeSet::new();
            let mut stack = vec![start];
            let mut expanded = HashSet::new();
            while let Some(id) = stack.pop() {
                if !expanded.insert(id) {
                    continue;
                }
                for target in nodes.get(id).map_or(&[][..], |s| s.edges.targets()) {
                    if let Target::Node(to) = target {
                        seen.insert(to.clone());
                        stack.push(to);
                    }
                }
            }
            (start.clone(), seen)
        })
        .collect()
}

/// A validated, immutable graph.
pub struct Graph {
    entry: Option<String>,
    nodes: BTreeMap<String, NodeSpec>,
    reachable: BTreeMap<String, BTreeSet<String>>,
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

    pub(crate) fn reaches(&self, from: &str, to: &str) -> bool {
        self.reachable.get(from).is_some_and(|set| set.contains(to))
    }
}
