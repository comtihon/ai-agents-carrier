//! What an agent is asked, and which stored attempt a step goes on from.

use carrier_core::ports::Repository;
use carrier_core::{json, Object, Result, Value};
use carrier_expr::render;
use carrier_net::mask::masker;
use chrono::Utc;

use super::AgentCall;
use crate::acp::prompt::{Checkpoint, CLARIFICATION};
use crate::limits::RESUME_NOTE;
use crate::model::{AgentTaskRecord, TaskStatus};
use crate::progress::Notes;
use crate::runtimes::final_output;
use crate::text::clip;

const PREVIOUS_TASK: &str = "You previously ran with this input and produced this output. Analyze the new input \
    against your previous output (e.g. answers received vs questions you asked). If your previous open points are \
    resolved, continue the original job from where you left off using the previous output plus the new information. \
    If key questions remain unanswered or unclear, emit context_sufficient=false with the unanswered questions.";
const PREVIOUS_CHARS: usize = 4000;

/// The attempts of the step in this run, newest first.
pub(super) async fn attempts(
    tasks: &dyn Repository<AgentTaskRecord>,
    call: &AgentCall<'_>,
) -> Result<Vec<AgentTaskRecord>> {
    let of_step = json!({ "run_id": call.run_id, "step_id": call.step_id });
    let mut found = tasks.find(of_step.as_object().cloned().unwrap_or_default()).await?;
    found.sort_by_key(|record| std::cmp::Reverse(record.created_at));
    Ok(found)
}

/// A new [`AgentCall::task_id`]. Random: a retried run comes to the same visit
/// of the same step again, and must not find what it did before.
pub fn new_task_id(run_id: &str, step_id: &str) -> String {
    format!("{run_id}_{step_id}_{}", uuid::Uuid::new_v4().simple())
}

/// Which attempt at the task of `call` this is, from 1.
fn number(call: &AgentCall<'_>, id: &str) -> Option<u32> {
    match id.strip_prefix(call.task_id)? {
        "" => Some(1),
        rest => rest.strip_prefix('-')?.parse().ok(),
    }
}

/// The last attempt at the task of `call`.
pub(super) fn latest<'r>(call: &AgentCall<'_>, attempts: &'r [AgentTaskRecord]) -> Option<&'r AgentTaskRecord> {
    let ours = attempts.iter().filter_map(|record| Some((number(call, &record.id)?, record)));
    ours.max_by_key(|(number, _)| *number).map(|(_, record)| record)
}

/// Whether the step has yet to act on this attempt. One that failed without
/// saying more is over: its step was cut off before it could fail.
pub(super) fn is_open(record: &AgentTaskRecord) -> bool {
    let told = || final_output(&record.outputs).is_some();
    !record.closed
        && match record.status {
            TaskStatus::Working | TaskStatus::Finished => true,
            TaskStatus::Failed => told(),
            TaskStatus::Limited => false,
        }
}

/// The attempt after `last`. Its id follows from the call, so two executions
/// that want to start it get the same one, and only one of them may.
pub(super) fn new_attempt(call: &AgentCall<'_>, last: Option<&AgentTaskRecord>, input: &Object) -> AgentTaskRecord {
    let now = Some(Utc::now());
    let id = match last.and_then(|last| number(call, &last.id)) {
        Some(number) => format!("{}-{}", call.task_id, number + 1),
        None => call.task_id.to_owned(),
    };
    AgentTaskRecord {
        id,
        run_id: call.run_id.to_owned(),
        step_id: call.step_id.to_owned(),
        agent_id: call.config.agent_id.clone(),
        visit: call.visit,
        input: input.iter().map(|(k, v)| (k.clone(), masker().mask_known(v.clone()))).collect(),
        created_at: now,
        updated_at: now,
        ..AgentTaskRecord::default()
    }
}

fn shortened(value: &Object) -> Object {
    let shorten = |value: &Value| match value {
        Value::String(text) if text.chars().count() > PREVIOUS_CHARS => {
            format!("{}…[truncated]", clip(text, PREVIOUS_CHARS)).into()
        }
        other => other.clone(),
    };
    value.iter().map(|(key, value)| (key.clone(), shorten(value))).collect()
}

/// What the agent did when a loop brought the run here the last time.
fn previous_task(call: &AgentCall<'_>, attempts: &[AgentTaskRecord]) -> Option<Value> {
    if call.visit <= 1 {
        return None;
    }
    let before = attempts.iter().find(|record| record.visit < call.visit && record.status == TaskStatus::Finished)?;
    let output = final_output(&before.outputs)?;
    Some(json!({ "guidance": PREVIOUS_TASK, "input": shortened(&before.input), "output": shortened(&output) }))
}

/// The input the agent gets.
pub(super) fn input(call: &AgentCall<'_>, attempts: &[AgentTaskRecord]) -> Object {
    let mapping = &call.config.input_mapping;
    let mut input: Object = if mapping.is_empty() {
        // Carrier's own bookkeeping is no input.
        call.state.iter().filter(|(key, _)| !key.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect()
    } else {
        mapping.iter().filter_map(|(from, to)| Some((to.clone(), call.state.get(from)?.clone()))).collect()
    };
    if call.origin.quota_restored {
        input.insert("resume_note".into(), RESUME_NOTE.into());
    }
    if let Some(template) = call.config.user_template.as_deref().filter(|t| !t.is_empty()) {
        // It is the task: the rest of the state travels when it is mapped only.
        if mapping.is_empty() {
            input.clear();
        }
        let mut task = render(template, call.state);
        if call.origin.quota_restored {
            task = format!("{task}\n\n{RESUME_NOTE}");
            input.remove("resume_note");
        }
        input.insert("request".into(), task.into());
    }
    if let Some(answers) = &call.origin.answers {
        input.insert(CLARIFICATION.into(), answers.clone());
    }
    if let Some(previous) = previous_task(call, attempts) {
        input.insert("previous_task".into(), previous);
    }
    input
}

/// Where the agent left off: what the caller knows, else what an attempt that
/// hit a usage limit stored on the run. The latter counts only while that
/// attempt is the last of `earlier`, the ones before the current.
pub(super) async fn checkpoint(
    call: &AgentCall<'_>,
    earlier: &[&AgentTaskRecord],
    notes: &Notes,
) -> Option<Checkpoint> {
    let read = |value: &Value| serde_json::from_value::<Checkpoint>(value.clone()).ok();
    let stored = notes.stored(carrier_core::live::QUOTA_CHECKPOINT).await.as_ref().and_then(read);
    let limited = |c: &Checkpoint| {
        let last = earlier.first().filter(|last| last.status == TaskStatus::Limited);
        last.is_some_and(|last| c.task_key.as_ref() == Some(&last.id))
    };
    let found = stored.filter(limited).or_else(|| call.origin.checkpoint.as_ref().and_then(read))?;
    // Another agent's says nothing to this one.
    Some(found).filter(|c| c.agent_id.as_ref().is_none_or(|id| *id == call.config.agent_id))
}
