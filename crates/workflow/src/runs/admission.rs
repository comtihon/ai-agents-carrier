//! The queue in front of a workflow with a concurrency limit.
//!
//! A run that waits for its turn is `running` for clients, with a live note at
//! the step it goes on with, and held by the replica that asks for the turn:
//! that way a peer takes a waiting run over like any other. Waiting never fails
//! a run. The slot is a lease of the run's id, so it survives a takeover, and
//! it runs out by itself when no replica is left.
//!
//! Carrier versions that do not know the limit start runs without asking, and
//! their runs are counted only once a replica of this version takes them over.

use std::time::Duration;

use carrier_core::concurrency::LimitKey;
use carrier_core::interrupt::Waiting;
use carrier_core::live::QUEUE_WAIT;
use carrier_core::model::{Run, RunStatus, StepStatus, WorkflowDefinition};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Checkpoint, Command};
use chrono::{DateTime, Utc};
use tokio::time::Instant;

use super::document::RunWriter;
use super::{Active, RunService};

/// How long a slot stays taken without a sign of life while an agent works
/// without the run. The job that looks after such agents renews it.
const DETACHED: Duration = Duration::from_secs(24 * 60 * 60);
/// A run whose ancestors are further away than this is not asked for them.
const MAX_DEPTH: usize = 10;

/// How an execution gets its slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    /// Behind everyone who has waited since before.
    Queue { since: DateTime<Utc> },
    /// At once, over the limit if need be: its work is going on already.
    Keep,
}

/// What came of waiting for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Granted,
    /// Another execution has the run.
    Lost,
    /// This process is stopping; the run keeps its place.
    Stopped,
}

enum Look {
    Over(Admission),
    Again(Duration),
}

/// The run that waits, and what is known about its place.
struct Waiter<'a> {
    run: &'a Run,
    writer: &'a RunWriter,
    turn: Turn,
    /// The state key of the note.
    note: String,
    /// What clients see now.
    shown: Option<Value>,
}

fn key(workflow_id: &str) -> String {
    LimitKey::Workflow(workflow_id.to_owned()).to_string()
}

fn is_note(key: &str, value: &Value) -> bool {
    key.starts_with(QUEUE_WAIT) && value["stage"] == "workflow"
}

fn notes(state: &Object) -> Vec<String> {
    state.iter().filter(|(key, value)| is_note(key, value)).map(|(key, _)| key.clone()).collect()
}

/// Since when `run`, as another execution left it, has queued.
fn queued_since(run: &Run) -> Option<DateTime<Utc>> {
    let (_, note) = run.state.iter().find(|(key, value)| is_note(key, value))?;
    note["since"].as_str()?.parse().ok()
}

impl Turn {
    pub(super) fn now() -> Self {
        Self::Queue { since: Utc::now() }
    }

    /// For a run whose executor is gone. It had a slot, unless it was seen
    /// waiting for one, has not begun, or was only just answered.
    pub(super) fn of_abandoned(run: &Run, checkpoint: Option<&Checkpoint>) -> Self {
        if let Some(since) = queued_since(run) {
            return Self::Queue { since };
        }
        match checkpoint {
            None if run.step_statuses.values().all(|s| *s == StepStatus::Pending) => {
                Self::Queue { since: run.created_at }
            }
            Some(checkpoint) if !checkpoint.tokens.is_empty() => {
                let all_wait = checkpoint.suspended().count() == checkpoint.tokens.len();
                if all_wait {
                    Self::of_suspended(checkpoint, Utc::now())
                } else {
                    Self::Keep
                }
            }
            _ => Self::Keep,
        }
    }

    /// For a run that nobody executed until now: only an agent kept its slot.
    pub(super) fn of_suspended(checkpoint: &Checkpoint, since: DateTime<Utc>) -> Self {
        let mut waits = checkpoint.suspended().filter_map(|(_, interrupt)| Waiting::from_interrupt(interrupt).ok());
        if waits.any(|waiting| matches!(waiting, Waiting::Agent { .. })) {
            Self::Keep
        } else {
            Self::Queue { since }
        }
    }
}

impl RunService {
    /// The limit of the stored definition: one changed meanwhile counts for
    /// runs that wait already.
    async fn workflow_limit(&self, workflow_id: &str) -> Result<Option<u32>> {
        let workflow = self.deps().workflows.get(workflow_id).await?;
        Ok(workflow.and_then(|workflow| workflow.max_concurrency).filter(|limit| *limit > 0))
    }

    /// Slots are renewed on every heartbeat of the run.
    fn slot_ttl(&self) -> Duration {
        self.0.config.slots.ttl.max(self.0.config.heartbeat * 4)
    }

    /// Wait for the run's turn. A storage failure delays it.
    pub(super) async fn admit(
        &self,
        run: &Run,
        writer: &RunWriter,
        workflow: &WorkflowDefinition,
        command: &Command,
        turn: Turn,
        active: &Active,
    ) -> Admission {
        let first = || workflow.steps.first().map(|step| step.id.clone());
        let step = match command {
            Command::Resume { node, .. } => Some(node.clone()),
            _ => run.current_step.clone().or_else(first),
        };
        let note = format!("{QUEUE_WAIT}{}", step.unwrap_or_default());
        let mut waiter = Waiter { run, writer, turn, note, shown: None };
        let mut held_until = Instant::now() + self.0.config.lease_ttl;
        loop {
            let asked = Instant::now();
            let look = tokio::select! {
                biased;
                () = active.lost.cancelled() => Ok(Look::Over(Admission::Lost)),
                look = self.look(&mut waiter) => look,
            };
            let look = match look {
                Ok(look) => {
                    held_until = asked + self.0.config.lease_ttl;
                    look
                }
                Err(error) => {
                    tracing::warn!(run = %run.id, %error, "could not ask for the run's turn");
                    // Without a lease anybody may have taken the run over.
                    let held = Instant::now() < held_until;
                    if held {
                        Look::Again(self.0.config.slots.poll)
                    } else {
                        Look::Over(Admission::Lost)
                    }
                }
            };
            let pause = match look {
                Look::Over(admission) => return admission,
                Look::Again(pause) => pause.min(self.0.config.heartbeat),
            };
            tokio::select! {
                biased;
                () = active.lost.cancelled() => {}
                () = self.0.closing.cancelled() => return Admission::Stopped,
                () = tokio::time::sleep(pause) => {}
            }
        }
    }

    async fn look(&self, waiter: &mut Waiter<'_>) -> Result<Look> {
        let Waiter { run, writer, .. } = *waiter;
        let Some(limit) = self.workflow_limit(&run.graph_id).await? else {
            if waiter.shown.is_some() {
                self.deps().leases.release(&key(&run.graph_id), &run.id).await?;
            }
            self.clear_note(waiter).await?;
            return Ok(Look::Over(Admission::Granted));
        };
        // Whoever has the run now decides about its place.
        if !self.holds(writer).await? {
            return Ok(Look::Over(Admission::Lost));
        }
        let (leases, key, ttl) = (&self.deps().leases, key(&run.graph_id), self.slot_ttl());
        if let Turn::Queue { .. } = waiter.turn {
            if self.is_within_its_workflow(run).await? {
                waiter.turn = Turn::Keep;
            }
        }
        let granted = match waiter.turn {
            Turn::Keep => {
                leases.acquire_over(&key, &run.id, ttl).await?;
                true
            }
            Turn::Queue { since } => leases.acquire(&key, &run.id, limit, ttl, since).await?,
        };
        if waiter.shown.is_none() {
            self.describe_slot(run).await;
        }
        if !self.holds(writer).await? {
            return Ok(Look::Over(Admission::Lost));
        }
        let Turn::Queue { since } = waiter.turn else {
            self.clear_note(waiter).await?;
            return Ok(Look::Over(Admission::Granted));
        };
        if granted {
            self.clear_note(waiter).await?;
            return Ok(Look::Over(Admission::Granted));
        }
        let (holders, queue) = leases.inspect(&key).await?;
        let position = queue.iter().position(|lease| lease.holder == run.id).unwrap_or(queue.len()) + 1;
        let shown = json!({
            "stage": "workflow", "key": key, "limit": limit, "position": position, "holders": holders.len(),
            "since": since, "agent_id": null,
        });
        self.show_note(waiter, shown).await?;
        Ok(Look::Again(self.0.config.slots.look_again(position)))
    }

    /// Whether `run` was started, however indirectly, by a run of its workflow
    /// that is still at work. That one may wait for `run`, so `run` must not
    /// wait for it.
    async fn is_within_its_workflow(&self, run: &Run) -> Result<bool> {
        let mut next = run.parent_run_id.clone();
        for _ in 0..MAX_DEPTH {
            let Some(id) = next else { break };
            let Some(parent) = self.deps().runs.get(&id).await? else { break };
            let at_work = matches!(parent.status, RunStatus::Running | RunStatus::WaitingAgent);
            if at_work && parent.graph_id == run.graph_id && queued_since(&parent).is_none() {
                return Ok(true);
            }
            next = parent.parent_run_id;
        }
        Ok(false)
    }

    async fn show_note(&self, waiter: &mut Waiter<'_>, note: Value) -> Result<()> {
        if waiter.shown.as_ref() == Some(&note) {
            return Ok(());
        }
        let (key, value) = (waiter.note.clone(), note.clone());
        let show = |run: &mut Run| {
            run.state.insert(key, value);
            // It waits: the run does not crash its server in a loop.
            run.recovery_attempts = 0;
        };
        waiter.writer.edit(show).await?;
        waiter.shown = Some(note);
        Ok(())
    }

    async fn clear_note(&self, waiter: &Waiter<'_>) -> Result<()> {
        let mut keys = notes(&waiter.run.state);
        if waiter.shown.is_some() && !keys.contains(&waiter.note) {
            keys.push(waiter.note.clone());
        }
        if keys.is_empty() {
            return Ok(());
        }
        self.deps().runs.unset_state(&waiter.run.id, &keys).await
    }

    /// Only for people: failing changes nothing.
    async fn describe_slot(&self, run: &Run) {
        let Value::Object(details) = json!({ "run_id": run.id, "workflow_id": run.graph_id }) else { return };
        if let Err(error) = self.deps().leases.annotate(&key(&run.graph_id), &run.id, details).await {
            tracing::warn!(run = %run.id, %error, "could not describe the run's slot");
        }
    }

    /// Hold the slot of a run that executes. A limit may be added while it
    /// does; from then on it counts.
    pub(super) async fn keep_turn(&self, run: &Run, ttl: Option<Duration>) -> Result<()> {
        if self.workflow_limit(&run.graph_id).await?.is_none() {
            return Ok(());
        }
        let (key, ttl) = (key(&run.graph_id), ttl.unwrap_or_else(|| self.slot_ttl()));
        if !self.deps().leases.renew(&key, &run.id, ttl).await? {
            self.deps().leases.acquire_over(&key, &run.id, ttl).await?;
            self.describe_slot(run).await;
        }
        Ok(())
    }

    /// Renew the slot of a run whose agent still works without it. One that has
    /// none gets none: the run may have ended meanwhile.
    pub(super) async fn renew_detached(&self, run: &Run) {
        if let Err(error) = self.deps().leases.renew(&key(&run.graph_id), &run.id, DETACHED).await {
            tracing::warn!(run = %run.id, %error, "could not renew the run's slot for its agent");
        }
    }

    /// Hold the slot of a run whose agent goes on without it.
    pub(super) async fn keep_turn_detached(&self, run: &Run) {
        if let Err(error) = self.keep_turn(run, Some(DETACHED)).await {
            tracing::warn!(run = %run.id, %error, "could not hold the run's slot for its agent");
        }
    }

    /// Give the slot, or the place in the queue, to the next run.
    pub(super) async fn give_turn(&self, run_id: &str, workflow_id: &str) {
        if let Err(error) = self.deps().leases.release(&key(workflow_id), run_id).await {
            // It runs out by itself.
            tracing::warn!(run = %run_id, %error, "could not release the run's slot");
        }
    }

    /// [`Self::give_turn`] and take the note off, for a run that is over.
    pub(super) async fn end_turn(&self, run: &Run) {
        self.give_turn(&run.id, &run.graph_id).await;
        let notes = notes(&run.state);
        if notes.is_empty() {
            return;
        }
        match self.deps().runs.unset_state(&run.id, &notes).await {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(error) => tracing::warn!(run = %run.id, %error, "could not take a note off the run"),
        }
    }

    /// The run was taken away. Whoever executes it uses its slot; when nobody
    /// does, this execution may have asked for it after the run let it go.
    pub(super) async fn leave_if_idle(&self, run: &Run) {
        match self.deps().runs.get(&run.id).await {
            Ok(Some(now)) if matches!(now.status, RunStatus::Running | RunStatus::WaitingAgent) => {}
            Ok(_) => self.give_turn(&run.id, &run.graph_id).await,
            Err(error) => tracing::warn!(run = %run.id, %error, "could not see whether the run is over"),
        }
    }
}
