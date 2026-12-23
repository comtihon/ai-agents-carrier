use std::collections::{BTreeSet, HashMap};
use std::future::pending;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::{
    Checkpoint, Checkpointer, Edges, EngineError, Graph, Interrupt, JoinPolicy, NodeContext, NodeError, NodeKind,
    NodeOutcome, Overwrite, Reducer, Route, State, StepFailure, Target, Token, TokenStatus,
};

// ── what the outside sees ───────────────────────────────────────────────────

/// How a finished step went.
#[derive(Debug, Clone, PartialEq)]
pub enum StepResult {
    Done,
    Skipped,
    Failed(String),
    /// Failed, and the run carried on.
    SoftFailed(String),
}

/// Something that happened to a run. Emitted after it was committed.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Started { node: String, visit: u32, attempt: u32 },
    Finished { node: String, result: StepResult, update: State },
    Retrying { node: String, attempt: u32, at: DateTime<Utc>, error: String },
    Suspended { node: String, interrupt: Interrupt },
    Resumed { node: String },
    Routed { from: String, to: Target, reason: String, starts_at: Option<DateTime<Utc>> },
    /// A branch arrived at a first-wins fan-in that had already proceeded.
    Superseded { node: String },
}

/// Projects committed transitions into a read model (a run document, a UI).
///
/// Delivery is at-most-once: after a crash between commit and delivery, rebuild
/// the projection from the checkpoint. An error stops the run's execution here.
#[async_trait]
pub trait Observer: Send + Sync {
    async fn on_commit(&self, checkpoint: &Checkpoint, events: &[Event]) -> Result<(), EngineError>;
}

pub struct NullObserver;

#[async_trait]
impl Observer for NullObserver {
    async fn on_commit(&self, _: &Checkpoint, _: &[Event]) -> Result<(), EngineError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suspended {
    pub node: String,
    pub interrupt: Interrupt,
}

/// Why execution returned.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    Completed(State),
    Failed { failure: StepFailure, state: State },
    /// A step declared the run's subject gone.
    Cancelled { reason: String, state: State },
    /// Every remaining branch waits for [`Command::Resume`].
    Paused { waiting: Vec<Suspended>, state: State },
    /// [`RunHandle::stop`] was called; the run can be continued with
    /// [`Command::Recover`].
    Stopped,
}

/// What to do with a run.
#[derive(Debug, Clone)]
pub enum Command {
    /// Begin at the graph's entry.
    Start(State),
    /// Create a checkpoint at `node`, e.g. for a run another engine began.
    Seed { node: String, state: State },
    /// Continue from the last commit, re-running steps that were interrupted.
    Recover,
    /// Deliver the value a suspended step waits for.
    Resume { node: String, value: Value },
    /// Continue a failed run at the step that failed.
    Retry,
    /// Go back to `node` with the state it last started from.
    RestartFrom(String),
}

// ── control of a live execution ─────────────────────────────────────────────

struct Delivery {
    node: String,
    value: Value,
    ack: oneshot::Sender<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResumeError {
    /// The execution ended before taking the value: use [`Command::Resume`].
    #[error("the run is not executing here")]
    NotExecuting,
    #[error("the step is not waiting")]
    NotWaiting,
}

/// Reaches an execution in progress. Cheap to clone.
#[derive(Clone)]
pub struct RunHandle {
    deliveries: mpsc::UnboundedSender<Delivery>,
    stop: CancellationToken,
}

impl RunHandle {
    /// Resume one branch while others still run. Returns once committed. A
    /// value that arrives just before its step suspends is held until it does.
    pub async fn resume(&self, node: impl Into<String>, value: Value) -> Result<(), ResumeError> {
        let (ack, acked) = oneshot::channel();
        self.deliveries
            .send(Delivery { node: node.into(), value, ack })
            .map_err(|_| ResumeError::NotExecuting)?;
        match acked.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ResumeError::NotWaiting),
            Err(_) => Err(ResumeError::NotExecuting),
        }
    }

    /// Abort the running steps and return [`Progress::Stopped`].
    pub fn stop(&self) {
        self.stop.cancel();
    }
}

/// The engine's end of a [`RunHandle`].
pub struct Inbox {
    deliveries: mpsc::UnboundedReceiver<Delivery>,
    stop: CancellationToken,
}

pub fn control() -> (RunHandle, Inbox) {
    let (tx, rx) = mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    (RunHandle { deliveries: tx, stop: stop.clone() }, Inbox { deliveries: rx, stop })
}

// ── engine ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct Engine {
    graph: Arc<Graph>,
    store: Arc<dyn Checkpointer>,
    observer: Arc<dyn Observer>,
    reducer: Arc<dyn Reducer>,
}

impl Engine {
    pub fn new(graph: Arc<Graph>, store: Arc<dyn Checkpointer>) -> Self {
        Self { graph, store, observer: Arc::new(NullObserver), reducer: Arc::new(Overwrite) }
    }

    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = observer;
        self
    }

    #[must_use]
    pub fn with_reducer(mut self, reducer: Arc<dyn Reducer>) -> Self {
        self.reducer = reducer;
        self
    }

    /// Execute without outside control.
    pub async fn run(&self, run_id: &str, command: Command) -> Result<Progress, EngineError> {
        let (_handle, inbox) = control();
        self.execute(run_id, command, inbox).await
    }

    /// Apply `command` and execute until the run ends, pauses or is stopped.
    pub async fn execute(&self, run_id: &str, command: Command, inbox: Inbox) -> Result<Progress, EngineError> {
        let mut events = Vec::new();
        let checkpoint = self.prepare(run_id, command, &mut events).await?;
        let mut execution = Execution {
            engine: self,
            checkpoint,
            events,
            tasks: JoinSet::new(),
            running: HashMap::new(),
            early: Vec::new(),
            inbox,
        };
        execution.commit().await?;
        execution.drive().await
    }

    async fn prepare(&self, run_id: &str, command: Command, events: &mut Vec<Event>) -> Result<Checkpoint, EngineError> {
        let stored = self.store.load(run_id).await?;
        let mut checkpoint = match command {
            Command::Start(state) => {
                if stored.is_some() {
                    return Err(EngineError::AlreadyStarted(run_id.to_owned()));
                }
                return Ok(Checkpoint::at(run_id, self.graph.entry(), state));
            }
            Command::Seed { node, state } => {
                self.require_node(&node)?;
                let mut checkpoint = Checkpoint::at(run_id, Some(&node), state);
                checkpoint.seq = stored.map_or(0, |c| c.seq);
                return Ok(checkpoint);
            }
            Command::RestartFrom(node) => {
                self.require_node(&node)?;
                let stored = stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?;
                let state = self.store.load_entry(run_id, &node).await?.unwrap_or(stored.state);
                let mut checkpoint = Checkpoint::at(run_id, Some(&node), state);
                checkpoint.seq = stored.seq;
                return Ok(checkpoint);
            }
            Command::Recover => stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?,
            Command::Resume { node, value } => {
                let mut checkpoint = stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?;
                if !deliver(&mut checkpoint, &node, value) {
                    return Err(EngineError::NotWaiting { run_id: run_id.to_owned(), node });
                }
                events.push(Event::Resumed { node });
                checkpoint
            }
            Command::Retry => {
                let mut checkpoint = stored.ok_or_else(|| EngineError::UnknownRun(run_id.to_owned()))?;
                let mut any = false;
                for token in &mut checkpoint.tokens {
                    if matches!(token.status, TokenStatus::Failed { .. }) {
                        token.status = TokenStatus::Ready;
                        token.attempt = 1;
                        any = true;
                    }
                }
                if !any {
                    return Err(EngineError::NothingToRetry(run_id.to_owned()));
                }
                checkpoint.visits.clear();
                checkpoint
            }
        };
        // Whoever ran these steps is gone: the commit below fences it out.
        for token in &mut checkpoint.tokens {
            if token.status == TokenStatus::Running {
                token.status = TokenStatus::Ready;
                token.recovered = true;
            }
        }
        Ok(checkpoint)
    }

    fn require_node(&self, node: &str) -> Result<(), EngineError> {
        match self.graph.node(node) {
            Some(_) => Ok(()),
            None => Err(EngineError::UnknownNode(node.to_owned())),
        }
    }
}

/// Hand `value` to the step suspended at `node`; false when there is none.
fn deliver(checkpoint: &mut Checkpoint, node: &str, value: Value) -> bool {
    let waiting = checkpoint
        .tokens
        .iter_mut()
        .find(|t| t.node == node && matches!(t.status, TokenStatus::Suspended { .. }));
    match waiting {
        Some(token) => {
            token.status = TokenStatus::Ready;
            token.resume = Some(value);
            true
        }
        None => false,
    }
}

type StepOutput = (u64, Result<NodeOutcome, NodeError>);

/// What the scheduler may do with a token that is `Ready`.
enum Admission {
    Launch,
    Wait,
    Discard,
}

/// One `execute` call: the checkpoint plus the steps running in this process.
struct Execution<'e> {
    engine: &'e Engine,
    checkpoint: Checkpoint,
    /// Events since the last commit.
    events: Vec<Event>,
    tasks: JoinSet<StepOutput>,
    running: HashMap<tokio::task::Id, u64>,
    /// Values for steps that are running and may be about to suspend.
    early: Vec<Delivery>,
    inbox: Inbox,
}

impl Execution<'_> {
    async fn commit(&mut self) -> Result<(), EngineError> {
        self.checkpoint.seq += 1;
        self.checkpoint.updated_at = Utc::now();
        self.engine.store.commit(&self.checkpoint).await?;
        let events = std::mem::take(&mut self.events);
        self.engine.observer.on_commit(&self.checkpoint, &events).await
    }

    async fn drive(&mut self) -> Result<Progress, EngineError> {
        loop {
            if let Some(progress) = self.launch().await? {
                return Ok(progress);
            }
            if self.checkpoint.tokens.is_empty() {
                return Ok(Progress::Completed(self.checkpoint.state.clone()));
            }
            let wake = self.next_wake();
            if self.tasks.is_empty() && wake.is_none() {
                return Ok(self.paused());
            }
            let sleep = async {
                match wake {
                    Some(at) => tokio::time::sleep((at - Utc::now()).to_std().unwrap_or_default()).await,
                    None => pending().await,
                }
            };
            tokio::select! {
                biased;
                () = self.inbox.stop.cancelled() => {
                    self.halt_steps().await;
                    self.commit().await?;
                    return Ok(Progress::Stopped);
                }
                Some(joined) = self.tasks.join_next_with_id() => {
                    let (token_id, output) = match joined {
                        Ok((task, (token_id, output))) => {
                            self.running.remove(&task);
                            (token_id, output)
                        }
                        Err(error) => {
                            let Some(token_id) = self.running.remove(&error.id()) else { continue };
                            (token_id, Err(NodeError::Fatal(format!("step crashed: {error}"))))
                        }
                    };
                    if let Some(progress) = self.settle(token_id, output).await? {
                        return Ok(progress);
                    }
                }
                Some(delivery) = self.inbox.deliveries.recv() => self.accept(delivery).await?,
                () = sleep => {}
            }
        }
    }

    // ── starting steps ──────────────────────────────────────────────────

    /// Start every token that may start. Returns when the run ends doing so.
    async fn launch(&mut self) -> Result<Option<Progress>, EngineError> {
        let now = Utc::now();
        for token in &mut self.checkpoint.tokens {
            if matches!(token.status, TokenStatus::Delayed { until } if until <= now) {
                token.status = TokenStatus::Ready;
            }
        }
        let mut starting = Vec::new();
        let mut changed = false;
        let ready = self.ready_ids();
        for id in ready {
            match self.admit(id) {
                Admission::Wait => {}
                Admission::Discard => changed = true,
                Admission::Launch => starting.push(id),
            }
        }
        // Fan-ins that wait for each other: let the oldest one go.
        if starting.is_empty() && !changed && self.tasks.is_empty() && self.only_blocked_joins() {
            if let Some(id) = self.ready_ids().first().copied() {
                self.absorb_siblings(id);
                starting.push(id);
            }
        }
        if starting.is_empty() {
            if changed {
                self.commit().await?;
            }
            return Ok(None);
        }
        for id in &starting {
            if let Some(failure) = self.mark_running(*id) {
                return self.fail(*id, failure).await.map(Some);
            }
        }
        self.save_entries(&starting).await?;
        self.commit().await?;
        for id in starting {
            self.spawn_step(id);
        }
        Ok(None)
    }

    fn ready_ids(&self) -> Vec<u64> {
        self.checkpoint.tokens.iter().filter(|t| t.status == TokenStatus::Ready).map(|t| t.id).collect()
    }

    fn only_blocked_joins(&self) -> bool {
        !self.checkpoint.tokens.is_empty() && self.checkpoint.tokens.iter().all(|t| t.status == TokenStatus::Ready)
    }

    fn admit(&mut self, id: u64) -> Admission {
        // Absorbed by a sibling earlier in this pass.
        let Some(token) = self.checkpoint.tokens.iter().find(|t| t.id == id).cloned() else {
            return Admission::Discard;
        };
        // Resuming, retrying or recovering: it was admitted before.
        if token.resume.is_some() || token.scratch.is_some() || token.recovered || token.attempt > 1 {
            return Admission::Launch;
        }
        match self.engine.graph.node(&token.node).map(|s| s.kind) {
            Some(NodeKind::Join(_)) => {
                if self.join_blocked(&token) {
                    return Admission::Wait;
                }
                self.absorb_siblings(id);
                Admission::Launch
            }
            Some(NodeKind::FirstWins) => {
                if self.latched(&token) {
                    self.events.push(Event::Superseded { node: token.node.clone() });
                    self.remove(id);
                    return Admission::Discard;
                }
                for fork in &token.forks {
                    self.checkpoint.latches.insert((token.node.clone(), *fork));
                }
                Admission::Launch
            }
            Some(NodeKind::Task) | None => Admission::Launch,
        }
    }

    /// A sibling branch can still arrive at this join.
    fn join_blocked(&self, token: &Token) -> bool {
        self.checkpoint.tokens.iter().any(|other| {
            other.id != token.id
                && !other.forks.is_disjoint(&token.forks)
                && if other.node == token.node {
                    matches!(other.status, TokenStatus::Delayed { .. })
                } else {
                    self.engine.graph.reaches(&other.node, &token.node)
                }
        })
    }

    /// Merge the sibling branches that arrived at the same join into one.
    fn absorb_siblings(&mut self, id: u64) {
        let Some(token) = self.checkpoint.token_mut(id).cloned() else { return };
        let mut forks = token.forks.clone();
        self.checkpoint.tokens.retain(|other| {
            let sibling = other.id != id
                && other.node == token.node
                && other.status == TokenStatus::Ready
                && !other.forks.is_disjoint(&token.forks);
            if sibling {
                forks.extend(&other.forks);
            }
            !sibling
        });
        if let Some(token) = self.checkpoint.token_mut(id) {
            token.forks = forks;
        }
        self.prune_forks();
    }

    fn latched(&self, token: &Token) -> bool {
        token.forks.iter().any(|fork| self.checkpoint.latches.contains(&(token.node.clone(), *fork)))
    }

    /// Forget fan-outs with a single branch left: there is nothing to join.
    fn prune_forks(&mut self) {
        let mut seen = HashMap::<u64, u32>::new();
        for fork in self.checkpoint.tokens.iter().flat_map(|t| &t.forks) {
            *seen.entry(*fork).or_default() += 1;
        }
        let live = |fork: &u64| seen.get(fork).is_some_and(|n| *n > 1);
        for token in &mut self.checkpoint.tokens {
            token.forks.retain(live);
        }
        self.checkpoint.latches.retain(|(_, fork)| live(fork));
    }

    fn remove(&mut self, id: u64) {
        self.checkpoint.tokens.retain(|t| t.id != id);
        self.prune_forks();
    }

    /// Count the visit and mark the token running, or say why it may not start.
    fn mark_running(&mut self, id: u64) -> Option<StepFailure> {
        let token = self.checkpoint.tokens.iter_mut().find(|t| t.id == id)?;
        let visits = self.checkpoint.visits.entry(token.node.clone()).or_default();
        let continues = token.resume.is_some() || token.scratch.is_some() || token.recovered || token.attempt > 1;
        if !continues || *visits == 0 {
            let limit = self.engine.graph.node(&token.node).and_then(|s| s.max_visits);
            if limit.is_some_and(|max| *visits >= max) {
                let error = format!("step '{}' exceeded max_loops={}", token.node, limit.unwrap_or_default());
                return Some(StepFailure { node: token.node.clone(), error });
            }
            *visits += 1;
        }
        token.status = TokenStatus::Running;
        self.events.push(Event::Started { node: token.node.clone(), visit: *visits, attempt: token.attempt });
        None
    }

    async fn save_entries(&self, ids: &[u64]) -> Result<(), EngineError> {
        for token in self.checkpoint.tokens.iter().filter(|t| ids.contains(&t.id)) {
            if token.resume.is_none() && token.attempt == 1 {
                let Checkpoint { run_id, state, .. } = &self.checkpoint;
                self.engine.store.save_entry(run_id, &token.node, state).await?;
            }
        }
        Ok(())
    }

    fn spawn_step(&mut self, id: u64) {
        let Some(token) = self.checkpoint.token_mut(id).cloned() else { return };
        let Some(spec) = self.engine.graph.node(&token.node) else { return };
        let node = Arc::clone(&spec.node);
        let ctx = NodeContext {
            run_id: self.checkpoint.run_id.clone(),
            visit: self.checkpoint.visits.get(&token.node).copied().unwrap_or(1),
            node: token.node,
            state: Arc::new(self.checkpoint.state.clone()),
            attempt: token.attempt,
            resume: token.resume,
            scratch: token.scratch,
            recovered: token.recovered,
            cancel: self.inbox.stop.child_token(),
        };
        let task = self.tasks.spawn(async move { (id, node.run(ctx).await) });
        self.running.insert(task.id(), id);
    }

    // ── finishing steps ─────────────────────────────────────────────────

    async fn settle(
        &mut self,
        id: u64,
        output: Result<NodeOutcome, NodeError>,
    ) -> Result<Option<Progress>, EngineError> {
        let Some(node) = self.checkpoint.token_mut(id).map(|t| t.node.clone()) else { return Ok(None) };
        let (update, result) = match output {
            Ok(NodeOutcome::Done(update)) => (update, StepResult::Done),
            Ok(NodeOutcome::Skipped) => {
                if let Some(visits) = self.checkpoint.visits.get_mut(&node) {
                    *visits = visits.saturating_sub(1);
                }
                (State::new(), StepResult::Skipped)
            }
            Ok(NodeOutcome::Failed { update, error }) => (update, StepResult::Failed(error)),
            Ok(NodeOutcome::SoftFailed { update, error }) => (update, StepResult::SoftFailed(error)),
            Ok(NodeOutcome::Suspend { interrupt, update, scratch }) => {
                self.suspend(id, &node, interrupt, update, scratch).await?;
                return Ok(None);
            }
            Err(NodeError::CancelRun(reason)) => {
                self.halt_steps().await;
                self.checkpoint.tokens.clear();
                let result = StepResult::Skipped;
                self.events.push(Event::Finished { node, result, update: State::new() });
                self.commit().await?;
                return Ok(Some(Progress::Cancelled { reason, state: self.checkpoint.state.clone() }));
            }
            Err(error) => {
                if self.schedule_retry(id, &node, &error) {
                    self.commit().await?;
                    return Ok(None);
                }
                let failure = error.at(&node);
                self.finished(&node, StepResult::Failed(failure.error.clone()), State::new());
                return self.fail(id, failure).await.map(Some);
            }
        };
        let failure = match &result {
            StepResult::Failed(error) => Some(StepFailure { node: node.clone(), error: error.clone() }),
            _ => None,
        };
        self.finished(&node, result, update);
        self.reject_early(&node);
        if let Err(failure) = self.advance(id, &node, failure).await {
            return self.fail(id, failure).await.map(Some);
        }
        self.commit().await?;
        Ok(None)
    }

    fn finished(&mut self, node: &str, result: StepResult, update: State) {
        self.engine.reducer.merge(&mut self.checkpoint.state, update.clone());
        self.events.push(Event::Finished { node: node.to_owned(), result, update });
    }

    async fn suspend(
        &mut self,
        id: u64,
        node: &str,
        interrupt: Interrupt,
        update: State,
        scratch: Option<Value>,
    ) -> Result<(), EngineError> {
        self.engine.reducer.merge(&mut self.checkpoint.state, update);
        if let Some(token) = self.checkpoint.token_mut(id) {
            token.status = TokenStatus::Suspended { interrupt: interrupt.clone() };
            token.attempt = 1;
            token.resume = None;
            token.recovered = false;
            token.scratch = scratch;
        }
        self.events.push(Event::Suspended { node: node.to_owned(), interrupt });
        self.commit().await?;
        if let Some(index) = self.early.iter().position(|d| d.node == node) {
            let delivery = self.early.remove(index);
            self.accept(delivery).await?;
        }
        Ok(())
    }

    fn schedule_retry(&mut self, id: u64, node: &str, error: &NodeError) -> bool {
        let NodeError::Transient(message) = error else { return false };
        let Some(policy) = self.engine.graph.node(node).map(|s| s.retry) else { return false };
        let Some(token) = self.checkpoint.token_mut(id) else { return false };
        if token.attempt >= policy.max_attempts {
            return false;
        }
        let at = Utc::now() + policy.backoff(token.attempt);
        token.attempt += 1;
        token.status = TokenStatus::Delayed { until: at };
        let (attempt, error) = (token.attempt, message.clone());
        self.events.push(Event::Retrying { node: node.to_owned(), attempt, at, error });
        true
    }

    /// Replace the token at `node` by tokens at its successors.
    async fn advance(&mut self, id: u64, node: &str, failure: Option<StepFailure>) -> Result<(), StepFailure> {
        let graph = Arc::clone(&self.engine.graph);
        let Some(spec) = graph.node(node) else { return Ok(()) };
        let forks = self.checkpoint.token_mut(id).map(|t| t.forks.clone()).unwrap_or_default();
        let (targets, delay) = match &spec.edges {
            Edges::To(target) => (vec![target.clone()], None),
            Edges::FanOut(targets) => (targets.clone(), None),
            Edges::Conditional { router, .. } => match router.route(&self.checkpoint.state).await {
                Ok(Route { target, delay, reason }) => {
                    let starts_at = delay.map(|d| Utc::now() + d);
                    let (from, to) = (node.to_owned(), target.clone());
                    self.events.push(Event::Routed { from, to, reason, starts_at });
                    (vec![target], starts_at)
                }
                Err(error) => return Err(failure.unwrap_or_else(|| error.at(node))),
            },
        };
        if let Some(failure) = failure {
            if !targets.iter().all(|target| self.survives_failure(node, target, &forks)) {
                return Err(failure);
            }
        }
        let mut forks = forks;
        if targets.len() > 1 {
            forks.insert(self.checkpoint.fresh_id());
        }
        self.checkpoint.tokens.retain(|t| t.id != id);
        for target in targets {
            if let Target::Node(next) = target {
                let token = self.checkpoint.spawn(&next, forks.clone());
                if let Some(until) = delay {
                    token.status = TokenStatus::Delayed { until };
                }
            }
        }
        self.prune_forks();
        Ok(())
    }

    /// Whether a failed step may be followed by `target`: only by itself (a
    /// loop-back that tries again) or by a fan-in that tolerates the failure.
    fn survives_failure(&self, node: &str, target: &Target, forks: &BTreeSet<u64>) -> bool {
        let Target::Node(next) = target else { return false };
        if next == node {
            return true;
        }
        match self.engine.graph.node(next).map(|s| s.kind) {
            Some(NodeKind::Join(JoinPolicy::Tolerant)) => true,
            Some(NodeKind::FirstWins) => {
                forks.iter().any(|fork| self.checkpoint.latches.contains(&(next.clone(), *fork)))
            }
            _ => false,
        }
    }

    async fn fail(&mut self, id: u64, failure: StepFailure) -> Result<Progress, EngineError> {
        self.halt_steps().await;
        if let Some(token) = self.checkpoint.token_mut(id) {
            token.status = TokenStatus::Failed { error: failure.error.clone() };
        }
        self.commit().await?;
        Ok(Progress::Failed { failure, state: self.checkpoint.state.clone() })
    }

    /// Abort the running steps; they run again when the run is continued.
    async fn halt_steps(&mut self) {
        self.inbox.stop.cancel();
        self.tasks.shutdown().await;
        self.running.clear();
        for token in &mut self.checkpoint.tokens {
            if token.status == TokenStatus::Running {
                token.status = TokenStatus::Ready;
                token.recovered = true;
            }
        }
    }

    // ── waiting ─────────────────────────────────────────────────────────

    async fn accept(&mut self, delivery: Delivery) -> Result<(), EngineError> {
        let Delivery { node, value, ack } = delivery;
        if deliver(&mut self.checkpoint, &node, value.clone()) {
            self.events.push(Event::Resumed { node });
            self.commit().await?;
            // The caller may have gone; the value is committed either way.
            let _ = ack.send(true);
        } else if self.checkpoint.tokens.iter().any(|t| t.node == node && t.status == TokenStatus::Running) {
            self.early.push(Delivery { node, value, ack });
        } else {
            let _ = ack.send(false);
        }
        Ok(())
    }

    /// `node` finished without suspending: nobody will take these values.
    fn reject_early(&mut self, node: &str) {
        for delivery in self.early.extract_if(.., |d| d.node == node) {
            let _ = delivery.ack.send(false);
        }
    }

    fn next_wake(&self) -> Option<DateTime<Utc>> {
        self.checkpoint
            .tokens
            .iter()
            .filter_map(|t| match t.status {
                TokenStatus::Delayed { until } => Some(until),
                _ => None,
            })
            .min()
    }

    fn paused(&self) -> Progress {
        let waiting = self
            .checkpoint
            .suspended()
            .map(|(token, interrupt)| Suspended { node: token.node.clone(), interrupt: interrupt.clone() })
            .collect();
        Progress::Paused { waiting, state: self.checkpoint.state.clone() }
    }
}
