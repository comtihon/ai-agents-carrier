use std::collections::HashMap;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::control::Delivery;
use crate::engine::deliver;
use crate::{
    Checkpoint, Edges, Engine, EngineError, Event, Inbox, Interrupt, JoinPolicy, NodeContext, NodeError, NodeKind,
    NodeOutcome, Progress, State, StepFailure, StepResult, Suspended, Target, Token, TokenStatus,
};

type StepOutput = (u64, Result<NodeOutcome, NodeError>);

/// What the scheduler may do with a token that is `Ready`.
enum Admission {
    Launch,
    Wait,
    Discard,
}

/// One [`Engine::execute`] call: the checkpoint plus the steps running in this
/// process.
pub(crate) struct Execution<'e> {
    engine: &'e Engine,
    checkpoint: Checkpoint,
    /// Events since the last commit.
    events: Vec<Event>,
    tasks: JoinSet<StepOutput>,
    running: HashMap<tokio::task::Id, u64>,
    /// Values for steps that are running and may be about to suspend.
    early: Vec<Delivery>,
    inbox: Inbox,
    /// Parent of every [`NodeContext::cancel`].
    cancel: CancellationToken,
}

impl<'e> Execution<'e> {
    pub(crate) fn new(engine: &'e Engine, checkpoint: Checkpoint, events: Vec<Event>, inbox: Inbox) -> Self {
        Self {
            engine,
            checkpoint,
            events,
            tasks: JoinSet::new(),
            running: HashMap::new(),
            early: Vec::new(),
            cancel: inbox.stop.child_token(),
            inbox,
        }
    }

    /// Commit the prepared checkpoint and execute it.
    pub(crate) async fn run(mut self) -> Result<Progress, EngineError> {
        // An error (another process took the run over) or a dropped future must
        // reach work the steps detached, too.
        let guard = self.cancel.clone().drop_guard();
        self.commit().await?;
        let progress = match self.ended() {
            Some(progress) => progress,
            None => self.drive().await?,
        };
        guard.disarm();
        Ok(progress)
    }

    /// The run ended earlier, but whoever executed it may not have learnt so.
    fn ended(&self) -> Option<Progress> {
        let state = || self.checkpoint.state.clone();
        if let Some(reason) = &self.checkpoint.cancelled {
            return Some(Progress::Cancelled { reason: reason.clone(), state: state() });
        }
        self.checkpoint.tokens.iter().find_map(|token| match &token.status {
            TokenStatus::Failed { error } => {
                let failure = StepFailure { node: token.node.clone(), error: error.clone() };
                Some(Progress::Failed { failure, state: state() })
            }
            _ => None,
        })
    }

    async fn commit(&mut self) -> Result<(), EngineError> {
        self.checkpoint.seq += 1;
        self.checkpoint.updated_at = Utc::now();
        self.engine.store.commit(&self.checkpoint).await?;
        let events = std::mem::take(&mut self.events);
        self.engine.observer.on_commit(&self.checkpoint, &events).await
    }

    async fn drive(&mut self) -> Result<Progress, EngineError> {
        loop {
            if self.checkpoint.tokens.is_empty() {
                return Ok(Progress::Completed(self.checkpoint.state.clone()));
            }
            if self.inbox.stop.is_cancelled() {
                self.halt_steps().await;
                self.commit().await?;
                return Ok(Progress::Stopped);
            }
            if let Some(progress) = self.launch().await? {
                return Ok(progress);
            }
            if self.checkpoint.tokens.is_empty() {
                continue;
            }
            let wake = self.next_wake();
            if self.tasks.is_empty() && wake.is_none() {
                match self.inbox.deliveries.try_recv() {
                    Ok(delivery) => self.accept(delivery).await?,
                    Err(_) => return Ok(self.paused()),
                }
                continue;
            }
            let sleep = async {
                match wake {
                    Some(at) => tokio::time::sleep((at - Utc::now()).to_std().unwrap_or_default()).await,
                    None => pending().await,
                }
            };
            tokio::select! {
                biased;
                () = self.inbox.stop.cancelled() => {}
                Some(joined) = self.tasks.join_next_with_id() => {
                    let (token_id, output) = match joined {
                        Ok((task, (token_id, output))) => {
                            self.running.remove(&task);
                            (token_id, output)
                        }
                        Err(error) => {
                            let Some(token_id) = self.running.remove(&error.id()) else { continue };
                            (token_id, Err(NodeError::Fatal(crash_message(error))))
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
        for id in self.ready_ids() {
            match self.admit(id) {
                Admission::Wait => {}
                Admission::Discard => changed = true,
                Admission::Launch => starting.push(id),
            }
        }
        if starting.is_empty() && !changed {
            starting.extend(self.break_deadlock());
        }
        if starting.is_empty() {
            if changed {
                self.commit().await?;
            }
            return Ok(None);
        }
        let before = self.events.len();
        for id in &starting {
            if let Err(failure) = self.mark_running(*id) {
                // None of them starts after all.
                self.events.truncate(before);
                return self.fail(*id, failure).await.map(Some);
            }
        }
        // Entries are written after the commit, so a process that lost the run
        // cannot overwrite them. Dying in between is fine: the recovered step
        // writes its entry again.
        self.commit().await?;
        self.save_entries(&starting).await?;
        for id in starting {
            self.spawn_step(id);
        }
        Ok(None)
    }

    fn ready_ids(&self) -> Vec<u64> {
        self.checkpoint.tokens.iter().filter(|t| t.status == TokenStatus::Ready).map(|t| t.id).collect()
    }

    fn admit(&mut self, id: u64) -> Admission {
        // Absorbed by a sibling earlier in this pass.
        let Some(token) = self.checkpoint.token(id).cloned() else { return Admission::Discard };
        if token.admitted {
            return Admission::Launch;
        }
        match self.engine.graph.node(&token.node).map(|s| s.kind) {
            Some(NodeKind::Join(_)) => {
                if self.checkpoint.join_blocked(&self.engine.graph, &token) {
                    return Admission::Wait;
                }
                self.checkpoint.absorb_siblings(id);
            }
            Some(NodeKind::FirstWins) => {
                if self.checkpoint.lost_race(id, &token.node) {
                    self.checkpoint.remove(id);
                    self.events.push(Event::Superseded { node: token.node });
                    return Admission::Discard;
                }
                self.checkpoint.win_race(id);
            }
            Some(NodeKind::Task) | None => {}
        }
        Admission::Launch
    }

    /// Joins that only wait for each other: let the most deeply nested one go.
    fn break_deadlock(&mut self) -> Option<u64> {
        let tokens = &self.checkpoint.tokens;
        if !self.tasks.is_empty() || tokens.iter().any(|t| t.status != TokenStatus::Ready) {
            return None;
        }
        let id = tokens.iter().rev().max_by_key(|t| t.forks.len())?.id;
        self.checkpoint.absorb_siblings(id);
        Some(id)
    }

    /// Count the visit and mark the token running, or say why it may not start.
    fn mark_running(&mut self, id: u64) -> Result<(), StepFailure> {
        let Some(token) = self.checkpoint.tokens.iter_mut().find(|t| t.id == id) else { return Ok(()) };
        let failure = |error: String| Err(StepFailure { node: token.node.clone(), error });
        let Some(spec) = self.engine.graph.node(&token.node) else {
            return failure(format!("step '{}' is no longer part of the workflow", token.node));
        };
        let visits = self.checkpoint.visits.entry(token.node.clone()).or_default();
        // Zero after a retry of the run, which grants the loops anew.
        if !token.admitted || *visits == 0 {
            if let Some(max) = spec.max_visits.filter(|max| *visits >= *max) {
                return failure(format!("step '{}' exceeded max_loops={max}", token.node));
            }
            *visits += 1;
        }
        token.admitted = true;
        token.status = TokenStatus::Running;
        self.events.push(Event::Started { node: token.node.clone(), visit: *visits, attempt: token.attempt });
        Ok(())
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
        let Some(token) = self.checkpoint.token(id).cloned() else { return };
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
            cancel: self.cancel.child_token(),
        };
        let task = self.tasks.spawn(async move { (id, node.run(ctx).await) }.in_current_span());
        self.running.insert(task.id(), id);
    }

    // ── finishing steps ─────────────────────────────────────────────────

    async fn settle(
        &mut self,
        id: u64,
        output: Result<NodeOutcome, NodeError>,
    ) -> Result<Option<Progress>, EngineError> {
        let Some(node) = self.checkpoint.token(id).map(|t| t.node.clone()) else { return Ok(None) };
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
                self.checkpoint.cancelled = Some(reason.clone());
                self.events.push(Event::Cancelled { node, reason });
                self.commit().await?;
                return Ok(self.ended());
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
        if let Err(failure) = self.advance(id, &node, failure).await {
            return self.fail(id, failure).await.map(Some);
        }
        self.reject_early(&node);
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
        let at = after(policy.backoff(token.attempt));
        token.attempt += 1;
        token.recovered = false;
        token.status = TokenStatus::Delayed { until: at };
        let (attempt, error) = (token.attempt, message.clone());
        self.events.push(Event::Retrying { node: node.to_owned(), attempt, at, error });
        true
    }

    /// Replace the token at `node` by tokens at its successors.
    async fn advance(&mut self, id: u64, node: &str, failure: Option<StepFailure>) -> Result<(), StepFailure> {
        let graph = Arc::clone(&self.engine.graph);
        let Some(spec) = graph.node(node) else { return Ok(()) };
        let mut routed = None;
        let targets = match &spec.edges {
            Edges::To(target) => vec![target.clone()],
            Edges::FanOut(targets) => targets.clone(),
            Edges::Conditional { router, targets } => match router.route(&self.checkpoint.state).await {
                Ok(route) if targets.contains(&route.target) => {
                    let target = route.target.clone();
                    routed = Some(route);
                    vec![target]
                }
                Ok(route) => {
                    let error =
                        format!("step '{node}' was routed to {:?}, which is not one of its routes", route.target);
                    return Err(failure.unwrap_or_else(|| StepFailure { node: node.to_owned(), error }));
                }
                Err(error) => return Err(failure.unwrap_or_else(|| error.at(node))),
            },
        };
        if let Some(failure) = failure {
            if !targets.iter().all(|target| self.survives_failure(id, node, target)) {
                return Err(failure);
            }
        }
        let mut starts_at = None;
        if let Some(route) = routed {
            starts_at = route.delay.map(after);
            let (from, to) = (node.to_owned(), route.target);
            self.events.push(Event::Routed { from, to, reason: route.reason, starts_at });
        }
        self.checkpoint.proceed(id, &targets, starts_at);
        Ok(())
    }

    /// Whether a failed step may be followed by `target`: only by itself (a
    /// loop-back that tries again) or by a fan-in that tolerates the failure.
    fn survives_failure(&self, id: u64, node: &str, target: &Target) -> bool {
        let Target::Node(next) = target else { return false };
        if next == node {
            return true;
        }
        match self.engine.graph.node(next).map(|s| s.kind) {
            Some(NodeKind::Join(JoinPolicy::Tolerant)) => true,
            Some(NodeKind::FirstWins) => self.checkpoint.lost_race(id, next),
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
        self.cancel.cancel();
        self.tasks.shutdown().await;
        self.running.clear();
        self.checkpoint.interrupt_running();
    }

    // ── waiting ─────────────────────────────────────────────────────────

    async fn accept(&mut self, delivery: Delivery) -> Result<(), EngineError> {
        let Delivery { node, value, ack } = delivery;
        if self.may_suspend(&node) && !self.checkpoint.suspended().any(|(token, _)| token.node == node) {
            self.early.push(Delivery { node, value, ack });
            return Ok(());
        }
        let delivered = deliver(&mut self.checkpoint, &node, value);
        if delivered {
            self.events.push(Event::Resumed { node });
            self.commit().await?;
        }
        // The caller may have gone; the value is committed either way.
        let _ = ack.send(delivered);
        Ok(())
    }

    /// A step at `node` has started and not finished: it may yet suspend.
    fn may_suspend(&self, node: &str) -> bool {
        let started = |t: &Token| match t.status {
            TokenStatus::Running => true,
            TokenStatus::Delayed { .. } => t.attempt > 1,
            _ => false,
        };
        self.checkpoint.tokens.iter().any(|t| t.node == node && started(t))
    }

    /// `node` finished without suspending: nobody will take these values.
    fn reject_early(&mut self, node: &str) {
        if self.may_suspend(node) {
            return;
        }
        let (rejected, kept) = std::mem::take(&mut self.early).into_iter().partition::<Vec<_>, _>(|d| d.node == node);
        self.early = kept;
        for Delivery { ack, .. } in rejected {
            let _ = ack.send(false);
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

/// `delay` from now, at most as far as the calendar goes.
fn after(delay: Duration) -> DateTime<Utc> {
    TimeDelta::from_std(delay)
        .ok()
        .and_then(|delay| Utc::now().checked_add_signed(delay))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

fn crash_message(error: JoinError) -> String {
    let Ok(panic) = error.try_into_panic() else { return "step was aborted".to_owned() };
    let text = panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned());
    format!("step crashed: {text}")
}
