use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::{Interrupt, State};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TokenStatus {
    /// May start as soon as the scheduler looks (fan-ins wait for siblings).
    Ready,
    /// Started; found in this status on load, the process died meanwhile.
    Running,
    /// Starts at `until`: a route's delay, a retry back-off or
    /// [`crate::NodeOutcome::Again`].
    Delayed { until: DateTime<Utc> },
    /// Waits for [`crate::Command::Resume`].
    Suspended { interrupt: Interrupt },
    /// The step that failed the run; [`Checkpoint::start_afresh`] lets it go on.
    Failed { error: String },
}

/// One pass through a fan-out. Ids grow, so the outermost fork sorts first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Fork {
    pub id: u64,
    /// The node that fanned out.
    pub node: String,
}

/// A step, mostly a fan-in, that the run passed without this branch. The branch
/// ends when it gets there, unless it goes through `fan_out` again: that is a
/// new race.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LostRace {
    pub fan_in: String,
    pub fan_out: String,
}

/// A failure of a step that the run went past: a fan-in let it, or somebody
/// restarted the run behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tolerated {
    pub error: String,
    /// What the step's branch does not reach any more, should it run again:
    /// the run went on from there without it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub lost: BTreeSet<LostRace>,
}

/// One active branch of a run: the node it stands at and how far it got.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Token {
    /// Never used again in the run, so it also names the visit.
    pub id: u64,
    pub node: String,
    #[serde(flatten)]
    pub status: TokenStatus,
    pub attempt: u32,
    /// The step has started before: a fan-in must not wait or race again.
    #[serde(default)]
    pub admitted: bool,
    /// Fan-outs this branch comes from. Branches of one fan-out share its fork
    /// until they are joined.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub forks: BTreeSet<Fork>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub lost: BTreeSet<LostRace>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub resume: Option<Value>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub scratch: Option<Value>,
    #[serde(default)]
    pub recovered: bool,
}

/// A stored `null` is a value; only a missing field is none.
fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(value).map(Some)
}

impl Token {
    /// The step goes on after a [`crate::NodeOutcome::Again`]. A suspended step
    /// has scratch too, but starts again only with a value.
    pub(crate) fn woken(&self) -> bool {
        self.scratch.is_some() && self.resume.is_none()
    }
}

/// The complete, self-sufficient position of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub run_id: String,
    /// Goes up by one with every commit; the compare-and-swap fence.
    pub seq: u64,
    pub state: State,
    pub tokens: Vec<Token>,
    pub visits: BTreeMap<String, u32>,
    /// Why a step cancelled the run ([`crate::NodeError::CancelRun`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<String>,
    /// The steps whose last result is a failure the run went past.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tolerated: BTreeMap<String, Tolerated>,
    pub next_id: u64,
    pub updated_at: DateTime<Utc>,
}

impl Checkpoint {
    /// A run about to start (or re-seeded) at `node`.
    pub fn at(run_id: impl Into<String>, node: Option<&str>, state: State) -> Self {
        let mut checkpoint = Self {
            run_id: run_id.into(),
            seq: 0,
            state,
            tokens: Vec::new(),
            visits: BTreeMap::new(),
            cancelled: None,
            tolerated: BTreeMap::new(),
            next_id: 1,
            updated_at: Utc::now(),
        };
        if let Some(node) = node {
            checkpoint.spawn(node);
        }
        checkpoint
    }

    /// The same run going on at `node` with `state`, whatever it did before.
    #[must_use]
    pub fn moved_to(&self, node: &str, state: State) -> Self {
        let mut moved = Self { seq: self.seq, next_id: self.next_id, ..Self::at(&*self.run_id, None, state) };
        moved.spawn(node);
        moved
    }

    /// Make token `id` begin its step again as a new visit, without the value
    /// it was resumed with: a stored failure would only fail it the same way.
    pub fn start_afresh(&mut self, id: u64) {
        let next = self.fresh_id();
        if let Some(token) = self.token_mut(id) {
            token.id = next;
            token.status = TokenStatus::Ready;
            token.attempt = 1;
            token.resume = None;
            token.scratch = None;
            token.recovered = false;
        }
    }

    /// Go past the failure of `node` without what it leads to: should it run
    /// again, its branch ends at each of `steps`, and where it ended in `before`.
    pub fn leave_behind<'a>(
        &mut self,
        node: &str,
        error: &str,
        before: Option<&Self>,
        steps: impl IntoIterator<Item = &'a String>,
    ) {
        let known = before.and_then(|before| before.tolerated.get(node));
        let mut lost = known.map(|failure| failure.lost.clone()).unwrap_or_default();
        lost.extend(steps.into_iter().map(|step| LostRace { fan_in: step.clone(), fan_out: String::new() }));
        self.tolerated.insert(node.to_owned(), Tolerated { error: error.to_owned(), lost });
    }

    /// Add a branch that runs the failed step `node` once more. If the run went
    /// past the failure, the branch ends where it did: what comes after is done
    /// already.
    pub fn run_again(&mut self, node: &str) {
        let lost = self.tolerated.get(node).map(|failure| failure.lost.clone()).unwrap_or_default();
        self.spawn(node).lost = lost;
    }

    /// Whether a branch ever stood at `node`, since the run was last moved.
    pub fn has_been_at(&self, node: &str) -> bool {
        self.visits.contains_key(node)
    }

    pub(crate) fn fresh_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(crate) fn spawn(&mut self, node: &str) -> &mut Token {
        let id = self.fresh_id();
        let index = self.tokens.len();
        self.tokens.push(Token {
            id,
            node: node.to_owned(),
            status: TokenStatus::Ready,
            attempt: 1,
            admitted: false,
            forks: BTreeSet::new(),
            lost: BTreeSet::new(),
            resume: None,
            scratch: None,
            recovered: false,
        });
        &mut self.tokens[index]
    }

    pub(crate) fn token(&self, id: u64) -> Option<&Token> {
        self.tokens.iter().find(|t| t.id == id)
    }

    pub(crate) fn token_mut(&mut self, id: u64) -> Option<&mut Token> {
        self.tokens.iter_mut().find(|t| t.id == id)
    }

    /// Whoever executed the running steps is gone or has aborted them.
    pub(crate) fn interrupt_running(&mut self) {
        for token in &mut self.tokens {
            if token.status == TokenStatus::Running {
                token.status = TokenStatus::Ready;
                token.recovered = true;
            }
        }
    }

    /// The suspended steps, in the order they were reached.
    pub fn suspended(&self) -> impl Iterator<Item = (&Token, &Interrupt)> {
        self.tokens.iter().filter_map(|t| match &t.status {
            TokenStatus::Suspended { interrupt } => Some((t, interrupt)),
            _ => None,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Another process advanced the run; the caller must stop executing it.
    #[error("run '{run_id}' was advanced by another process (at seq {seq})")]
    Stale { run_id: String, seq: u64 },
    #[error("checkpoint store: {0}")]
    Backend(String),
}

/// Where checkpoints live. Implementations must make `commit` atomic.
#[async_trait]
pub trait Checkpointer: Send + Sync {
    async fn load(&self, run_id: &str) -> Result<Option<Checkpoint>, StoreError>;

    /// Store `checkpoint` if the stored sequence number is `checkpoint.seq - 1`
    /// (or nothing is stored and it is 1); [`StoreError::Stale`] otherwise.
    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), StoreError>;

    /// Remember the state `node` starts from, to go back to it later.
    /// Only the latest entry per node is needed.
    async fn save_entry(&self, run_id: &str, node: &str, state: &State) -> Result<(), StoreError>;

    async fn load_entry(&self, run_id: &str, node: &str) -> Result<Option<State>, StoreError>;

    async fn delete(&self, run_id: &str) -> Result<(), StoreError>;
}
