//! Checkpoints for runs that have none, and for ones that were cut short.
//!
//! A run the Python engine began exists here only as its document. Its state
//! is rebuilt from the outputs of the finished steps and what the document
//! keeps of the state; where it stands is read from its routing journal.

use std::collections::BTreeSet;

use carrier_core::interrupt::Waiting;
use carrier_core::live::is_live;
use carrier_core::model::{Run, RunPause, RunStatus, StepStatus};
use carrier_core::step::Step;
use carrier_core::{Object, Value};
use carrier_graph::{Checkpoint, Graph, Passage, Token, TokenStatus};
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

/// The state a run goes on with. Beyond the outputs of its finished steps that
/// is what earlier rounds of a loop left: their steps are not finished any more.
fn state_to_go_on_with(run: &Run, steps: &[Step]) -> Object {
    let mut state = rebuilt_state(run, steps);
    // Written when a run pauses for a person, so older than the outputs at any
    // other time.
    let is_current = run.status == RunStatus::WaitingApproval;
    for (key, value) in &run.state {
        let of_a_step = !key.starts_with('_') && key != "error";
        if of_a_step && (is_current || !state.contains_key(key)) {
            state.insert(key.clone(), value.clone());
        }
    }
    state
}

pub(super) fn drop_per_attempt(state: &mut Object) {
    for key in PER_ATTEMPT.iter().chain(&[VISIT_COUNTS]) {
        state.shift_remove(*key);
    }
}

/// Where a run without a checkpoint stands, not committed yet. `None`: all its
/// steps are done. Without a graph only one branch is found.
pub(super) fn checkpoint(run: &Run, steps: &[Step], graph: Option<&Graph>) -> Option<Checkpoint> {
    let state = state_to_go_on_with(run, steps);
    let journal: Vec<Passage<'_>> = run.routing_log.iter().filter_map(passage).collect();
    let Some(graph) = graph.filter(|_| !journal.is_empty()) else {
        return position(run, steps).map(|step| Checkpoint::at(&run.id, Some(&step.id), state));
    };
    let waiting = run.waiting_transition.as_ref().map(|t| Passage::Routed { from: &t.source, to: &t.target });
    let journal: Vec<Passage<'_>> = journal.into_iter().chain(waiting).collect();
    let done: BTreeSet<&str> = steps.iter().filter(|s| is_done(run, s)).map(|s| s.id.as_str()).collect();
    Some(Checkpoint::replayed(&run.id, graph, state, &journal, &done))
}

fn passage(entry: &Value) -> Option<Passage<'_>> {
    let text = |key: &str| entry.get(key).and_then(Value::as_str);
    match text("event")? {
        "node_start" => Some(Passage::Started(text("node")?)),
        "route" => Some(Passage::Routed { from: text("node")?, to: text("target")? }),
        _ => None,
    }
}

/// Where a run without a journal goes on: the step it was at, else the first
/// one that is not done.
fn position<'a>(run: &Run, steps: &'a [Step]) -> Option<&'a Step> {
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
/// Other branches that worked or waited begin their step again, so each asks
/// its own question.
pub(super) fn suspended_checkpoint(
    run: &Run,
    steps: &[Step],
    graph: Option<&Graph>,
    step: &str,
    waiting: Waiting,
) -> Checkpoint {
    let stands = checkpoint(run, steps, graph).filter(|c| c.tokens.iter().any(|token| token.node == step));
    let mut checkpoint = stands.unwrap_or_else(|| Checkpoint::at(&run.id, Some(step), state_to_go_on_with(run, steps)));
    checkpoint.seq = 1;
    checkpoint.visits.insert(step.to_owned(), 1);
    if let Some(token) = checkpoint.tokens.iter_mut().find(|token| token.node == step) {
        token.admitted = true;
        token.recovered = false;
        token.status = TokenStatus::Suspended { interrupt: waiting.into_interrupt() };
    }
    checkpoint
}

/// Let an ended run go on: the step that failed begins again, and so do the
/// steps of the other branches that waited, for the agents and approvals they
/// waited for ended with the run. What goes on as it was is the delay of a
/// route, and a step that was cut off while it worked: it still knows what it
/// has done.
pub(super) fn rewind(mut checkpoint: Checkpoint) -> Checkpoint {
    checkpoint.seq += 1;
    // Loops start anew, but where the run has been stays known.
    checkpoint.visits.values_mut().for_each(|visits| *visits = 0);
    let goes_on = |token: &Token| match token.status {
        TokenStatus::Delayed { .. } => !token.admitted,
        TokenStatus::Ready => token.resume.is_none() && token.scratch.is_none(),
        _ => false,
    };
    let again: Vec<u64> = checkpoint.tokens.iter().filter(|token| !goes_on(token)).map(|token| token.id).collect();
    for id in again {
        checkpoint.start_afresh(id);
    }
    checkpoint
}
