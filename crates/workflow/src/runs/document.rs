//! Keeps the run document, which clients read, in step with the checkpoint.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use carrier_core::interrupt::Waiting;
use carrier_core::live::{is_live, PENDING_QUESTION};
use carrier_core::model::{Run, RunStatus, StepStatus, WaitingTransition};
use carrier_core::ports::RunStore;
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Checkpoint, EngineError, Event, Observer, StepResult, Target};
use chrono::{DateTime, Utc};

use super::mailbox::Mailbox;
use crate::definition::END_MARKER;
use crate::on_finish;
use crate::outputs::input_snapshot;
use crate::trace::{self, Tracer};
use carrier_steps::notify::request_id;

/// Pseudo step in `step_outputs` with what a paused run waits for.
pub(super) const INTERRUPT: &str = "__interrupt__";

/// Why the open steps of a run that somebody ended have failed.
pub(super) const TERMINATED: &str = "Terminated by user";

/// In the output of a failed step: its author chose to ignore the failure.
const IGNORED: &str = "__step_error__";

/// Writes one run on behalf of the execution that holds `epoch`.
#[derive(Clone)]
pub(super) struct RunWriter {
    pub(super) store: Arc<dyn RunStore>,
    pub(super) run_id: String,
    pub(super) epoch: u64,
}

impl RunWriter {
    pub(super) fn new(store: Arc<dyn RunStore>, run: &Run) -> Self {
        Self { store, run_id: run.id.clone(), epoch: run.epoch }
    }

    /// Change the stored run. Only what `change` changed is written, so what
    /// others write meanwhile stays (see [`RunStore`] for who owns what).
    /// [`Error::Conflict`] when someone else has taken the run over since.
    pub(super) async fn edit(&self, change: impl FnOnce(&mut Run) + Send) -> Result<Run> {
        let read = self.store.get(&self.run_id).await?.ok_or_else(|| Error::NotFound("Run not found".into()))?;
        if read.epoch != self.epoch {
            return Err(Error::Conflict(format!("run '{}' was taken over by another execution", self.run_id)));
        }
        let mut run = read.clone();
        change(&mut run);
        run.updated_at = Utc::now();
        self.store.update_changed(&read, &run).await?;
        Ok(run)
    }
}

/// Every step of a definition, not started.
pub(super) fn pending(steps: &[Step]) -> BTreeMap<String, StepStatus> {
    steps.iter().map(|s| (s.id.clone(), StepStatus::Pending)).collect()
}

pub(super) fn is_open(status: StepStatus) -> bool {
    matches!(
        status,
        StepStatus::Running | StepStatus::WaitingApproval | StepStatus::WaitingClarification | StepStatus::WaitingQuota
    )
}

/// Record that `step_id` failed with `error`, keeping what it had written.
pub(super) fn fail_step(run: &mut Run, step_id: &str, error: &str) {
    run.step_statuses.insert(step_id.to_owned(), StepStatus::Failed);
    store_error(&mut run.step_outputs, step_id, error);
}

fn store_error(outputs: &mut Object, step_id: &str, error: &str) {
    let output = outputs.entry(step_id.to_owned()).or_insert_with(|| json!({}));
    if let Some(output) = output.as_object_mut() {
        // That was an earlier failure.
        output.shift_remove(IGNORED);
        output.insert("error".into(), error.into());
    }
}

/// The failed steps of `run` whose failure is not ignored, with their errors.
pub(super) fn failures(run: &Run) -> Vec<(&str, &str)> {
    let mut failures = Vec::new();
    for (step, _) in run.step_statuses.iter().filter(|(_, status)| **status == StepStatus::Failed) {
        let recorded = |key: &str| run.step_outputs.get(step)?.get(key);
        if recorded(IGNORED).is_none_or(|marker| marker["step"] != *step) {
            let error = recorded("error").and_then(Value::as_str).unwrap_or("no error was recorded");
            failures.push((step.as_str(), error));
        }
    }
    failures
}

/// Where a working agent's question was posted. A step that asks has these in
/// the checkpoint; the callback that asks for an agent writes them past it.
const ASKED_AT: [&str; 2] = ["_slack_ask_context_ts", "_slack_ask_context_channel"];

/// The checkpoint's state plus what others write past it: live keys, the
/// `on_finish` record, and where an open question of an agent was posted.
/// Those are taken as stored, so a commit neither changes nor removes them.
pub(super) fn merged_state(checkpoint: &Object, stored: &Object) -> Object {
    let asking = stored.get(PENDING_QUESTION).is_some_and(|question| !question.is_null());
    let past = |key: &str| {
        is_live(key) || key == on_finish::RECORD || (asking && ASKED_AT.contains(&key) && !checkpoint.contains_key(key))
    };
    let own = checkpoint.iter().filter(|(key, _)| !is_live(key));
    own.chain(stored.iter().filter(|(key, _)| past(key))).map(|(key, value)| (key.clone(), value.clone())).collect()
}

/// Correct the statuses of steps no branch stands at. The events of a commit
/// are lost when the process dies right after it, so a step may look busy or
/// not started, or as if the run had been stopped at it, although it is done.
pub(super) fn show_passed(run: &mut Run, checkpoint: &Checkpoint) {
    let active: HashSet<&str> = checkpoint.tokens.iter().map(|t| t.node.as_str()).collect();
    let gone = if checkpoint.cancelled.is_some() { StepStatus::Skipped } else { StepStatus::Finished };
    for (step, status) in run.step_statuses.iter_mut().filter(|(step, _)| !active.contains(step.as_str())) {
        let unseen = *status == StepStatus::Pending && checkpoint.has_been_at(step);
        let stopped = *status == StepStatus::Failed && forget_stop(run.step_outputs.get_mut(step));
        if is_open(*status) || unseen || stopped {
            *status = gone;
            if let Some(failure) = checkpoint.tolerated.get(step) {
                *status = StepStatus::Failed;
                store_error(&mut run.step_outputs, step, &failure.error);
            }
        }
    }
}

/// Take back that a step failed because somebody ended the run.
fn forget_stop(output: Option<&mut Value>) -> bool {
    let Some(output) = output.and_then(Value::as_object_mut) else { return false };
    let stopped = output.get("error").is_some_and(|error| error == TERMINATED);
    if stopped {
        output.shift_remove("error");
    }
    stopped
}

pub(super) struct Projection {
    writer: RunWriter,
    steps: BTreeMap<String, Step>,
    mailbox: Mailbox,
    tracer: Tracer,
    /// Until when the time of this execution is counted.
    counted: Mutex<DateTime<Utc>>,
}

impl Projection {
    pub(super) fn new(writer: RunWriter, steps: &[Step], mailbox: Mailbox, tracer: Tracer) -> Self {
        let steps = steps.iter().map(|s| (s.id.clone(), s.clone())).collect();
        Self { writer, steps, mailbox, tracer, counted: Mutex::new(Utc::now()) }
    }

    fn apply(&self, run: &mut Run, checkpoint: &Checkpoint, events: &[Event]) {
        for event in events {
            self.apply_event(run, checkpoint, event);
        }
        self.tracer.store(&run.id, &mut run.trace_data, events);
        let now = Utc::now();
        let since = std::mem::replace(&mut *self.counted.lock().unwrap_or_else(PoisonError::into_inner), now);
        trace::add_latency(&mut run.trace_data, since, now);
        show_passed(run, checkpoint);
        let waiting =
            checkpoint.suspended().filter_map(|(token, i)| Some((token.id, Waiting::from_interrupt(i).ok()?)));
        // With its name, so that an answer can say which one it is about.
        let shown = |(token, waiting): (u64, Waiting)| match &waiting {
            Waiting::Approval { payload, .. } => {
                json!({ "value": waiting.payload(), "request": request_id(token, payload) })
            }
            _ => json!({ "value": waiting.payload() }),
        };
        let interrupts: Vec<Value> = waiting.map(shown).collect();
        if interrupts.is_empty() {
            run.step_outputs.remove(INTERRUPT);
        } else {
            run.step_outputs.insert(INTERRUPT.into(), interrupts.into());
        }
        run.state = merged_state(&checkpoint.state, &run.state);
    }

    fn apply_event(&self, run: &mut Run, checkpoint: &Checkpoint, event: &Event) {
        let visit = |node: &str| checkpoint.visits.get(node).copied().unwrap_or_default();
        match event {
            // Another look of a step that never stopped running for clients.
            Event::Started { node, woken: true, .. } => {
                run.step_statuses.insert(node.clone(), StepStatus::Running);
            }
            Event::Started { node, visit, attempt, woken: false } => {
                run.step_statuses.insert(node.clone(), StepStatus::Running);
                run.current_step = Some(node.clone());
                if let Some(step) = self.steps.get(node) {
                    let snapshot = input_snapshot(step, &checkpoint.state);
                    run.step_inputs.insert(node.clone(), Value::Object(snapshot));
                }
                if *attempt == 1 {
                    run.routing_log.push(log_entry("node_start", node, "", "", *visit));
                }
                if run.waiting_transition.as_ref().is_some_and(|w| w.target == *node) {
                    run.waiting_transition = None;
                }
            }
            Event::Finished { node, result, update } => finish_step(run, node, result, update),
            Event::Retrying { node, attempt, at, error } => {
                tracing::info!(run = %run.id, step = %node, attempt, %at, %error, "step will be retried");
            }
            Event::Sleeping { node, until } => {
                tracing::debug!(run = %run.id, step = %node, %until, "step looks again later");
                run.step_statuses.insert(node.clone(), StepStatus::Running);
                // It works: the run does not crash its server in a loop.
                run.recovery_attempts = 0;
            }
            Event::Suspended { node, interrupt } => {
                let Ok(waiting) = Waiting::from_interrupt(interrupt) else { return };
                run.step_statuses.insert(node.clone(), waiting.step_status());
                show_waiting(run, &waiting);
            }
            Event::Resumed { node } => {
                run.step_statuses.insert(node.clone(), StepStatus::Running);
                if run.pause.as_ref().is_some_and(|p| p.step_id == *node) {
                    run.pause = None;
                }
            }
            Event::Routed { from, to, reason, starts_at } => {
                let target = match to {
                    Target::Node(id) => id.as_str(),
                    Target::End => END_MARKER,
                };
                run.routing_log.push(log_entry("route", from, target, reason, visit(from)));
                if let Some(at) = starts_at {
                    let now = Utc::now();
                    run.waiting_transition = Some(WaitingTransition {
                        source: from.clone(),
                        target: target.to_owned(),
                        wait_seconds: (*at - now).as_seconds_f64().max(0.0).round(),
                        started_at: now,
                    });
                }
            }
            Event::Superseded { node } => {
                tracing::debug!(run = %run.id, step = %node, "a branch ended where the run had gone on without it");
            }
            Event::Cancelled { node, .. } => {
                run.step_statuses.insert(node.clone(), StepStatus::Skipped);
            }
        }
    }
}

fn finish_step(run: &mut Run, node: &str, result: &StepResult, update: &Object) {
    let mut output = update.clone();
    let status = match result {
        StepResult::Done => StepStatus::Finished,
        StepResult::Skipped => StepStatus::Skipped,
        StepResult::Failed(error) => {
            output.entry("error").or_insert_with(|| error.clone().into());
            StepStatus::Failed
        }
        StepResult::SoftFailed(error) => {
            output.insert(IGNORED.into(), json!({ "step": node, "error": error }));
            StepStatus::Failed
        }
    };
    run.step_statuses.insert(node.to_owned(), status);
    run.step_outputs.insert(node.to_owned(), Value::Object(output));
    // Progress was made: the run does not crash its server in a loop.
    run.recovery_attempts = 0;
}

fn log_entry(event: &str, node: &str, target: &str, condition: &str, iteration: u32) -> Value {
    json!({
        "ts": Utc::now(), "event": event, "node": node, "target": target, "condition": condition,
        "iteration": iteration,
    })
}

#[async_trait]
impl Observer for Projection {
    async fn on_commit(&self, checkpoint: &Checkpoint, events: &[Event]) -> Result<(), EngineError> {
        let failed = |e: Error| EngineError::Observer(e.to_string());
        self.writer.edit(|run| self.apply(run, checkpoint, events)).await.map_err(failed)?;
        for event in events {
            if let Event::Resumed { node } = event {
                self.mailbox.remove(&self.writer.run_id, node).await.map_err(failed)?;
            }
        }
        Ok(())
    }
}

fn show_waiting(run: &mut Run, waiting: &Waiting) {
    match waiting {
        Waiting::Agent { agent_url } => run.agent_url = Some(agent_url.clone()),
        Waiting::Quota(pause) => run.pause = Some(pause.clone()),
        Waiting::Approval { .. } | Waiting::Questions(_) => {}
    }
}

/// Fields of a paused run: the most urgent of what it waits for decides.
pub(super) fn show_paused(run: &mut Run, waiting: &[(String, Waiting)]) {
    let urgency = |waiting: &Waiting| match waiting {
        Waiting::Approval { .. } | Waiting::Questions(_) => 0,
        Waiting::Agent { .. } => 1,
        Waiting::Quota(_) => 2,
    };
    for (step, waiting) in waiting {
        run.step_statuses.insert(step.clone(), waiting.step_status());
        show_waiting(run, waiting);
    }
    if let Some((step, first)) = waiting.iter().min_by_key(|(_, w)| urgency(w)) {
        run.status = first.run_status();
        run.current_step = Some(step.clone());
    }
}

/// Fields of a run whose branches have all come to their end. A fan-in may have
/// let them go past a failure; unless the step ignores it, the run has failed.
pub(super) fn show_completed(run: &mut Run) {
    let failures = failures(run);
    let Some((first, _)) = failures.first() else { return show_ended(run, RunStatus::Completed, None) };
    let first = (*first).to_owned();
    let error: Vec<String> = failures.iter().map(|(step, error)| format!("step '{step}' failed: {error}")).collect();
    show_ended(run, RunStatus::Failed, Some(&error.join("; ")));
    run.current_step = Some(first);
}

/// Fields of a run that is over. A failed one keeps the step it was at.
pub(super) fn show_ended(run: &mut Run, status: RunStatus, error: Option<&str>) {
    run.status = status;
    if status != RunStatus::Failed {
        run.current_step = None;
    }
    run.waiting_transition = None;
    run.pause = None;
    if let Some(error) = error {
        run.state.insert("error".into(), error.into());
    }
}

#[cfg(test)]
#[path = "document_tests.rs"]
mod tests;
