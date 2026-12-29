//! Texts carrier writes to an agent during a session.

use carrier_core::{json, Object, Value};
use carrier_expr::truthy;
use serde::{Deserialize, Serialize};

use crate::text::clip;

const TASK_KEYS: [&str; 3] = ["request", "task", "prompt"];
pub const CLARIFICATION: &str = "clarification_context";

const CONTINUE: &str = "You were interrupted before you finished. Continue the task from where you stopped; do not \
    redo work that is already done.";

/// The task as one message: what is asked first, then the other inputs as
/// named sections. The system prompt is not part of it.
pub fn task_text(input: &Object) -> String {
    let is_task = |key: &&str| input.get(*key).and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty());
    let main = TASK_KEYS.iter().find(|k| is_task(k)).and_then(|k| input[*k].as_str());
    let mut parts: Vec<String> = main.map(str::to_owned).into_iter().collect();
    let body = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    for (key, value) in input {
        let repeated = TASK_KEYS.contains(&key.as_str()) && value.as_str() == main;
        let empty = match value {
            Value::Bool(_) | Value::Number(_) => false,
            other => !truthy(other),
        };
        if !repeated && !empty && !key.starts_with('_') && key != CLARIFICATION {
            parts.push(format!("## {key}\n{}", body(value)));
        }
    }
    if let Some(context) = input.get(CLARIFICATION).filter(|v| truthy(v)) {
        parts.push(format!("## Clarification context\n{}", body(context)));
    }
    if parts.is_empty() {
        json!(input).to_string()
    } else {
        parts.join("\n\n")
    }
}

/// What a stopped attempt leaves for the next one: its session and directory,
/// and, for a machine or agent that cannot take them up, its plan and last
/// steps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Checkpoint {
    pub agent_id: Option<String>,
    pub task_key: Option<String>,
    pub runner_id: Option<String>,
    pub acp_agent: Option<String>,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    /// Names the workspace archive: the first attempt's run, so that every
    /// attempt restores and uploads the same one.
    pub workspace_run_id: Option<String>,
    pub workspace_uri: Option<String>,
    pub plan: Option<String>,
    pub recent: Vec<String>,
    pub limited_at: Option<String>,
    /// Asked by the attempt; the answers are in the input of the next one.
    pub questions: Vec<String>,
}

impl Checkpoint {
    /// What an attempt of `agent_id` on the given machine can use. A session
    /// and a directory belong to the machine and ACP agent that had them.
    pub fn usable(mut self, agent_id: &str, runner_id: Option<&str>, acp_agent: Option<&str>) -> Option<Self> {
        if self.agent_id.as_deref().is_some_and(|id| id != agent_id) {
            return None;
        }
        if self.runner_id.as_deref() != runner_id || self.acp_agent.as_deref() != acp_agent {
            (self.session_id, self.cwd) = (None, None);
        }
        Some(self)
    }

    /// For the session that goes on where this attempt stopped.
    pub(crate) fn continuation(&self, input: &Object) -> String {
        if self.questions.is_empty() {
            return CONTINUE.into();
        }
        let answers = input.get(CLARIFICATION).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned));
        format!("The answers to your questions:\n{}\n\nContinue the task with them.", answers.unwrap_or_default())
    }

    /// Added to the first prompt of a new session that takes over the work.
    pub(crate) fn note(&self) -> String {
        let (title, why) = if !self.questions.is_empty() {
            ("## Resumed with answers", "stopped to ask questions; the answers are above")
        } else if self.limited_at.is_some() {
            ("## Resumed after a usage limit", "stopped when the agent's account ran out of quota")
        } else {
            ("## Resumed after an interruption", "was cut off")
        };
        let mut parts = vec![
            title.to_owned(),
            format!(
                "An earlier attempt at this task {why}. Its working directory is your current directory: inspect it \
                 (e.g. `git status`, `git log`, notes or logs it left) and continue from there. Do not redo work that \
                 is already done or already pushed."
            ),
        ];
        if let Some(plan) = self.plan.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            parts.extend(["### Its plan when it stopped".into(), plan.into()]);
        }
        if !self.recent.is_empty() {
            let lines: Vec<String> = self.recent.iter().map(|l| format!("- {}", clip(l, 500))).collect();
            parts.extend(["### Its last steps (oldest first)".into(), lines.join("\n")]);
        }
        parts.join("\n\n")
    }
}

/// Messages people or other agents sent while the agent worked.
pub(crate) fn message_text(messages: &[String]) -> String {
    format!(
        "Message from the orchestrator:\n{}\n\nTake it into account and continue the task. End with the required \
         output, as before.",
        messages.join("\n\n")
    )
}

/// Asks again for an output that was not in the required form.
pub(crate) fn output_reminder(fields: &[String]) -> String {
    format!(
        "Your answer did not include the required output. Reply with ONLY a JSON object with these fields: {}, \
         step_status (\"ok\" or \"failed\") and, when failed, step_error. No prose.",
        fields.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_comes_first() {
        let input = json!({
            "ticket": {"id": 1}, "request": "Fix it", "task": "Fix it", "_hidden": 1, "empty": "", "none": null,
            "clarification_context": "use main", "count": 0,
        });
        assert_eq!(
            task_text(input.as_object().unwrap()),
            "Fix it\n\n## ticket\n{\n  \"id\": 1\n}\n\n## count\n0\n\n## Clarification context\nuse main"
        );
        assert_eq!(task_text(json!({"_a": 1}).as_object().unwrap()), "{\"_a\":1}");
    }

    #[test]
    fn a_checkpoint_of_another_place_keeps_only_the_knowledge() {
        let checkpoint = Checkpoint {
            agent_id: Some("a".into()),
            runner_id: Some("r".into()),
            session_id: Some("s".into()),
            cwd: Some("/w".into()),
            plan: Some("- x".into()),
            recent: vec!["did y".into()],
            ..Checkpoint::default()
        };
        assert_eq!(checkpoint.clone().usable("b", Some("r"), None), None);
        assert_eq!(checkpoint.clone().usable("a", Some("r"), None), Some(checkpoint.clone()));
        let elsewhere = checkpoint.usable("a", Some("other"), None).unwrap();
        assert_eq!((&elsewhere.session_id, &elsewhere.cwd), (&None, &None));
        let note = elsewhere.note();
        assert!(note.contains("Its plan when it stopped\n\n- x") && note.contains("- did y"), "{note}");
    }
}
