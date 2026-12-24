//! Checkpoints for runs that have none, and for ones that were cut short.
//!
//! A run the Python engine began exists here only as its document. Its state
//! is rebuilt from the outputs of the finished steps, which is what that
//! engine did when it continued a run.

use carrier_core::interrupt::Waiting;
use carrier_core::live::is_live;
use carrier_core::model::{Run, RunPause, RunStatus, StepStatus};
use carrier_core::step::Step;
use carrier_core::{Object, Value};
use carrier_graph::{Checkpoint, TokenStatus};
use serde::Deserialize;

use super::document::INTERRUPT;

/// Internal keys that belong to one attempt: kept, they would suppress the
/// notifications of the next.
const PER_ATTEMPT: [&str; 3] = ["_slack_ask_context_ts", "_slack_ask_context_channel", "_pending_question"];
/// Loop counters: a run that is continued by hand gets its loops anew.
const VISIT_COUNTS: &str = "_visit_counts";

fn is_done(run: &Run, step: &Step) -> bool {
    matches!(run.step_statuses.get(&step.id), Some(StepStatus::Finished | StepStatus::Skipped))
}

/// The state after `steps`, the finished ones in definition order.
pub(super) fn rebuilt_state(run: &Run, steps: &[Step]) -> Object {
    let mut state = Object::new();
    state.insert("request".into(), run.user_request.clone().into());
    for step in steps.iter().filter(|s| is_done(run, s)) {
        if let Some(output) = run.step_outputs.get(&step.id).and_then(Value::as_object) {
            state.extend(output.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }
    for (key, value) in &run.state {
        // Live keys stay in the document; a copy here would outlive them.
        let internal =
            (key.starts_with('_') && !is_live(key)) || matches!(key.as_str(), "trigger_payload" | "trigger_info");
        if internal && !value.is_null() && !state.contains_key(key) {
            state.insert(key.clone(), value.clone());
        }
    }
    drop_per_attempt(&mut state);
    state
}

pub(super) fn drop_per_attempt(state: &mut Object) {
    for key in PER_ATTEMPT.iter().chain(&[VISIT_COUNTS]) {
        state.shift_remove(*key);
    }
}

/// Where a run without a checkpoint goes on: the step it was at, else the
/// first one that is not done.
pub(super) fn position<'a>(run: &Run, steps: &'a [Step]) -> Option<&'a Step> {
    let failed = steps.iter().find(|s| run.step_statuses.get(&s.id) == Some(&StepStatus::Failed));
    let current = || steps.iter().find(|s| run.current_step.as_ref() == Some(&s.id) && !is_done(run, s));
    failed
        .filter(|_| run.status == RunStatus::Failed)
        .or_else(current)
        .or_else(|| steps.iter().find(|s| !is_done(run, s)))
}

/// What a paused run without a checkpoint waits for, read from its document.
pub(super) fn waiting_from_document(run: &Run) -> Option<(String, Waiting)> {
    let step = run.current_step.clone()?;
    let shown = run.step_outputs.get(INTERRUPT).and_then(|i| i.get(0)?.get("value"));
    let waiting = match run.status {
        RunStatus::WaitingApproval => {
            let payload = shown.and_then(Value::as_object).cloned().unwrap_or_default();
            let questions = payload.get("questions").filter(|_| payload.get("type") == Some(&"ask_context".into()));
            match questions.map(Vec::<String>::deserialize) {
                Some(Ok(questions)) => Waiting::Questions(questions),
                _ => {
                    let rejection_continues = payload.get("type") == Some(&"dynamic_approval".into());
                    Waiting::Approval { payload, rejection_continues }
                }
            }
        }
        RunStatus::WaitingAgent => Waiting::Agent { agent_url: run.agent_url.clone().unwrap_or_default() },
        RunStatus::WaitingQuota => Waiting::Quota(run.pause.clone().unwrap_or_else(|| RunPause {
            reason: "quota".into(),
            step_id: step.clone(),
            key: None,
            job_ids: Vec::new(),
            agent_id: None,
            message: String::new(),
            resets_at: None,
            resume_at: run.updated_at,
            since: run.updated_at,
            waits: 0,
        })),
        _ => return None,
    };
    Some((step, waiting))
}

/// A checkpoint of `run` suspended at `step`, ready to be committed.
pub(super) fn suspended_checkpoint(run: &Run, steps: &[Step], step: &str, waiting: Waiting) -> Checkpoint {
    let mut checkpoint = Checkpoint::at(&run.id, Some(step), rebuilt_state(run, steps));
    checkpoint.seq = 1;
    checkpoint.visits.insert(step.to_owned(), 1);
    for token in &mut checkpoint.tokens {
        token.admitted = true;
        token.status = TokenStatus::Suspended { interrupt: waiting.clone().into_interrupt() };
    }
    checkpoint
}

/// Make the branches of an ended run that did not fail themselves start their
/// step afresh: the agents and approvals they waited for ended with the run,
/// and a deadline a polling step keeps has passed. Only the delay of a route
/// goes on.
pub(super) fn rewind(mut checkpoint: Checkpoint) -> Checkpoint {
    checkpoint.seq += 1;
    checkpoint.visits.clear();
    for token in &mut checkpoint.tokens {
        let kept = match token.status {
            TokenStatus::Delayed { .. } => !token.admitted,
            TokenStatus::Failed { .. } => true,
            _ => false,
        };
        if !kept {
            token.status = TokenStatus::Ready;
            token.attempt = 1;
            token.resume = None;
            token.scratch = None;
        }
    }
    checkpoint
}
