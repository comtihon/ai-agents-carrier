use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_graph::{
    Checkpoint, Checkpointer, Command, Edges, Engine, EngineError, Event, Graph, GraphBuilder, Interrupt, JoinPolicy,
    MemoryCheckpointer, Node, NodeContext, NodeError, NodeKind, NodeOutcome, NodeSpec, Observer, Progress, Route,
    Router, State, StoreError, Target, TokenStatus,
};
use serde_json::{json, Value};

pub const RUN: &str = "r1";

pub type StepResult = Result<NodeOutcome, NodeError>;
type StepFuture = Pin<Box<dyn Future<Output = StepResult> + Send>>;

struct FnNode<F>(F);

#[async_trait]
impl<F: Fn(NodeContext) -> StepFuture + Send + Sync> Node for FnNode<F> {
    async fn run(&self, ctx: NodeContext) -> StepResult {
        (self.0)(ctx).await
    }
}

pub fn step<F, Fut>(f: F) -> Arc<dyn Node>
where
    F: Fn(NodeContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = StepResult> + Send + 'static,
{
    Arc::new(FnNode(move |ctx| -> StepFuture { Box::pin(f(ctx)) }))
}

/// Adds one to the state key named like the step.
pub fn count() -> Arc<dyn Node> {
    step(|ctx| async move { Ok(bump(&ctx)) })
}

pub fn bump(ctx: &NodeContext) -> NodeOutcome {
    NodeOutcome::set(ctx.node.clone(), number(&ctx.state, &ctx.node) + 1)
}

/// Like [`count`], after `ms` milliseconds.
pub fn slow(ms: u64) -> Arc<dyn Node> {
    step(move |ctx| async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(bump(&ctx))
    })
}

/// Suspends, then stores what it was resumed with under its own name.
pub fn ask() -> Arc<dyn Node> {
    step(|ctx| async move {
        Ok(match ctx.resume {
            Some(value) => NodeOutcome::set(ctx.node, value),
            None => NodeOutcome::suspend(Interrupt::new("approval", json!({ "at": ctx.node }))),
        })
    })
}

/// Looks `times` times, `pause` apart, then stores what it saw of itself:
/// `[visit, attempt, recovered]`, and one mark per look in `<node>_looks`.
pub fn poll(times: i64, pause: Duration) -> Arc<dyn Node> {
    step(move |ctx| async move {
        let looks = ctx.scratch.as_ref().and_then(|s| s["looks"].as_i64()).unwrap_or(0) + 1;
        let update = State::from_iter([(format!("{}_looks", ctx.node), json!(looks))]);
        if looks < times {
            return Ok(NodeOutcome::Again { after: pause, update, scratch: json!({ "looks": looks }) });
        }
        let seen = json!([ctx.visit, ctx.attempt, ctx.recovered]);
        Ok(NodeOutcome::Done(update.into_iter().chain([(ctx.node, seen)]).collect()))
    })
}

/// Records a failure, the way a step without an exception fails.
pub fn failing() -> Arc<dyn Node> {
    step(|_| async { Ok(NodeOutcome::Failed { update: State::new(), error: "boom".into() }) })
}

pub fn number(state: &State, key: &str) -> i64 {
    state.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub fn target(id: &str) -> Target {
    if id == "END" {
        Target::End
    } else {
        Target::node(id)
    }
}

pub fn to(id: &str) -> Edges {
    Edges::To(target(id))
}

pub fn fan(ids: &[&str]) -> Edges {
    Edges::FanOut(ids.iter().map(|id| target(id)).collect())
}

struct FnRouter<F>(F);

#[async_trait]
impl<F: Fn(&State) -> Result<Route, NodeError> + Send + Sync> Router for FnRouter<F> {
    async fn route(&self, state: &State) -> Result<Route, NodeError> {
        (self.0)(state)
    }
}

pub fn router(targets: &[&str], f: impl Fn(&State) -> Result<Route, NodeError> + Send + Sync + 'static) -> Edges {
    Edges::Conditional { router: Arc::new(FnRouter(f)), targets: targets.iter().map(|id| target(id)).collect() }
}

pub fn route(id: &str) -> Route {
    Route { target: target(id), delay: None, reason: format!("to {id}") }
}

/// Go to `back` until the counter `key` reaches `times`, then to `next`.
pub fn until(key: &'static str, times: i64, back: &'static str, next: &'static str) -> Edges {
    router(&[back, next], move |state| Ok(route(if number(state, key) < times { back } else { next })))
}

pub trait Build {
    fn task(self, id: &str, node: Arc<dyn Node>, edges: Edges) -> Self;
    fn join(self, id: &str, edges: Edges) -> Self;
    fn kind(self, id: &str, kind: NodeKind, edges: Edges) -> Self;
}

impl Build for GraphBuilder {
    fn task(self, id: &str, node: Arc<dyn Node>, edges: Edges) -> Self {
        self.node(id, NodeSpec::task(node, edges))
    }

    fn join(self, id: &str, edges: Edges) -> Self {
        self.kind(id, NodeKind::Join(JoinPolicy::AllSucceed), edges)
    }

    fn kind(self, id: &str, kind: NodeKind, edges: Edges) -> Self {
        self.node(id, NodeSpec { kind, ..NodeSpec::task(count(), edges) })
    }
}

/// Everything the observer saw, as short lines.
#[derive(Default)]
pub struct Journal(pub Mutex<Vec<String>>);

impl Journal {
    pub fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    pub fn count(&self, line: &str) -> usize {
        self.lines().iter().filter(|l| *l == line).count()
    }
}

#[async_trait]
impl Observer for Journal {
    async fn on_commit(&self, _: &Checkpoint, events: &[Event]) -> Result<(), EngineError> {
        let lines = events.iter().map(|event| match event {
            Event::Started { node, visit, attempt, woken: false } => format!("start {node} {visit}.{attempt}"),
            Event::Started { node, visit, attempt, woken: true } => format!("wake {node} {visit}.{attempt}"),
            Event::Finished { node, result, .. } => format!("finish {node} {result:?}"),
            Event::Retrying { node, attempt, error, .. } => format!("retry {node} {attempt} {error}"),
            Event::Suspended { node, interrupt } => format!("suspend {node} {}", interrupt.kind),
            Event::Sleeping { node, .. } => format!("sleep {node}"),
            Event::Resumed { node } => format!("resume {node}"),
            Event::Routed { from, to, reason, .. } => format!("route {from} {to:?} {reason}"),
            Event::Superseded { node } => format!("superseded {node}"),
            Event::Cancelled { node, reason } => format!("cancelled {node} {reason}"),
        });
        self.0.lock().unwrap().extend(lines);
        Ok(())
    }
}

pub struct Bench {
    pub store: Arc<MemoryCheckpointer>,
    pub journal: Arc<Journal>,
    pub engine: Engine,
}

impl Bench {
    pub fn new(graph: Graph) -> Self {
        let store = Arc::new(MemoryCheckpointer::default());
        Self::with_store(graph, store.clone(), store)
    }

    pub fn with_store(graph: Graph, used: Arc<dyn Checkpointer>, store: Arc<MemoryCheckpointer>) -> Self {
        let journal = Arc::new(Journal::default());
        let engine = Engine::new(Arc::new(graph), used).with_observer(journal.clone());
        Self { store, journal, engine }
    }

    pub async fn start(&self) -> Progress {
        self.run(Command::Start(State::new())).await
    }

    /// Execute a command that must not hang.
    pub async fn run(&self, command: Command) -> Progress {
        self.try_run(command).await.unwrap()
    }

    pub async fn try_run(&self, command: Command) -> Result<Progress, EngineError> {
        tokio::time::timeout(Duration::from_secs(10), self.engine.run(RUN, command)).await.expect("the run hangs")
    }

    pub async fn resume(&self, node: &str, value: impl Into<Value>) -> Progress {
        self.run(Command::Resume { node: node.into(), value: value.into() }).await
    }

    /// Let the failed step go on as another visit; false when there is none.
    pub async fn mend(&self) -> bool {
        let mut checkpoint = self.checkpoint().await;
        let failed = checkpoint.tokens.iter().find(|t| matches!(t.status, TokenStatus::Failed { .. })).map(|t| t.id);
        let Some(failed) = failed else { return false };
        checkpoint.start_afresh(failed);
        checkpoint.visits.clear();
        checkpoint.seq += 1;
        self.store.commit(&checkpoint).await.unwrap();
        true
    }

    /// Run again from `node` with `state`.
    pub async fn restart(&self, node: &str, state: State) -> Progress {
        let mut moved = self.checkpoint().await.moved_to(node, state);
        moved.seq += 1;
        self.store.commit(&moved).await.unwrap();
        self.run(Command::Recover).await
    }

    pub async fn retry(&self) -> Progress {
        assert!(self.mend().await, "nothing failed");
        self.run(Command::Recover).await
    }

    /// Execute `command` for a moment, stop, and return where the run stands.
    pub async fn stopped_after(&self, command: Command) -> Checkpoint {
        let (handle, inbox) = carrier_graph::control();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            handle.stop();
        };
        let (progress, ()) = tokio::join!(self.engine.execute(RUN, command, inbox), stop);
        assert_eq!(progress.unwrap(), Progress::Stopped);
        self.checkpoint().await
    }

    pub async fn checkpoint(&self) -> Checkpoint {
        self.store.load(RUN).await.unwrap().unwrap()
    }
}

pub fn graph(entry: &str, builder: GraphBuilder) -> Graph {
    builder.build(Some(entry)).unwrap()
}

pub fn completed(progress: Progress) -> Value {
    match progress {
        Progress::Completed(state) => Value::Object(state),
        other => panic!("not completed: {other:?}"),
    }
}

/// `node: error` of a failed run.
pub fn failed(progress: Progress) -> String {
    match progress {
        Progress::Failed { failure, .. } => format!("{}: {}", failure.node, failure.error),
        other => panic!("not failed: {other:?}"),
    }
}

/// The nodes a paused run waits at.
pub fn waiting(progress: Progress) -> Vec<String> {
    match progress {
        Progress::Paused { waiting, .. } => waiting.into_iter().map(|w| w.node).collect(),
        other => panic!("not paused: {other:?}"),
    }
}

/// When a [`Dying`] store loses the process: before or after the write landed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Death {
    BeforeWrite,
    AfterWrite,
}

/// Fails one commit, as if the process died there.
pub struct Dying {
    pub inner: Arc<MemoryCheckpointer>,
    pub death: Death,
    /// Commits that still succeed; `None` once it has died.
    pub left: Mutex<Option<usize>>,
}

#[async_trait]
impl Checkpointer for Dying {
    async fn load(&self, run_id: &str) -> Result<Option<Checkpoint>, StoreError> {
        self.inner.load(run_id).await
    }

    async fn commit(&self, checkpoint: &Checkpoint) -> Result<(), StoreError> {
        let dies = {
            let mut left = self.left.lock().unwrap();
            let dies = *left == Some(0);
            *left = left.and_then(|n| n.checked_sub(1));
            dies
        };
        if !dies || self.death == Death::AfterWrite {
            self.inner.commit(checkpoint).await?;
        }
        if dies {
            return Err(StoreError::Backend("process died".into()));
        }
        Ok(())
    }

    async fn save_entry(&self, run_id: &str, node: &str, state: &State) -> Result<(), StoreError> {
        self.inner.save_entry(run_id, node, state).await
    }

    async fn load_entry(&self, run_id: &str, node: &str) -> Result<Option<State>, StoreError> {
        self.inner.load_entry(run_id, node).await
    }

    async fn delete(&self, run_id: &str) -> Result<(), StoreError> {
        self.inner.delete(run_id).await
    }
}
