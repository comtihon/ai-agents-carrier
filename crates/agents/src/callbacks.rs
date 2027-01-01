//! What an agent on the HTTP protocol reports about itself while it works:
//! `/runs/{run_id}/agent/*`. The caller has checked its callback grant.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::interrupt::Resume;
use carrier_core::model::{Run, RunKind, RunStatus};
use carrier_core::ports::{ChatAddon, Notifier, Repository, RunResumer, RunStore, Suspension};
use carrier_core::{json, live, Error, Object, Result, Value};
use carrier_net::mask::masker;
use tokio::time::Instant;

use crate::model::{edit, AgentTaskRecord, TaskStatus};
use crate::progress::Notes;

/// State key of the question an agent waits on; also shown to people.
pub const QUESTION: &str = live::PENDING_QUESTION;
const ANSWER: &str = live::PENDING_ANSWER;
const SERVERS: &str = live::ACTIVE_MCP_SERVERS;
const TOOLS: &str = live::ACTIVE_TOOLS;
const LONG_POLL: Duration = Duration::from_secs(600);
/// The answer may arrive at another replica, so it is looked up.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// Use cases behind the agent callback routes.
#[derive(Clone)]
pub struct AgentCallbacks {
    pub runs: Arc<dyn RunStore>,
    pub tasks: Arc<dyn Repository<AgentTaskRecord>>,
    pub resumer: Arc<dyn RunResumer>,
    pub notifier: Arc<dyn Notifier>,
}

fn state(key: &str, value: Value) -> Object {
    Object::from_iter([(format!("state.{key}"), value)])
}

impl AgentCallbacks {
    async fn run(&self, run_id: &str) -> Result<Run> {
        self.runs.get(run_id).await?.ok_or_else(|| Error::NotFound("Run not found".into()))
    }

    /// `POST output`: `{run_id, status: "resuming" | "failed"}`. Agents are
    /// polled for their output; this is for those that push it.
    pub async fn output(&self, run_id: &str, output: Object) -> Result<Value> {
        let run = self.run(run_id).await?;
        if !matches!(run.status, RunStatus::WaitingAgent | RunStatus::Running) {
            let status = json!(run.status);
            let status = status.as_str().unwrap_or_default();
            return Err(Error::Conflict(format!("Run is not in a state to receive agent output (status={status})")));
        }
        let failure = output.get("error").map(|e| format!("Agent error: {}", carrier_expr::python_str(e)));
        let status = if failure.is_some() { "failed" } else { "resuming" };
        if run.status == RunStatus::WaitingAgent {
            let value = failure.map_or(Resume::AgentOutput { output }, |error| Resume::AgentFailed { error });
            self.resumer.resume(run_id, None, value).await?;
            return Ok(json!({ "run_id": run_id, "status": status }));
        }
        // The step is polling the agent and finds the output on its record.
        let of_run = json!({ "run_id": run_id, "status": TaskStatus::Working });
        let mut working = self.tasks.find(of_run.as_object().cloned().unwrap_or_default()).await?;
        working.retain(|record| record.agent_url.is_some());
        let of_step = working.iter().find(|r| Some(&r.step_id) == run.current_step.as_ref());
        let record = of_step.or(working.first());
        let record = record.ok_or_else(|| Error::Conflict("No agent of this run is working".into()))?;
        let delivered = masker().mask_known(json!({ "type": "final", "content": output }));
        edit(&*self.tasks, &record.id, |record| {
            record.status = if failure.is_some() { TaskStatus::Failed } else { TaskStatus::Finished };
            record.outputs.push(delivered.clone());
            true
        })
        .await?;
        Ok(json!({ "run_id": run_id, "status": status }))
    }

    /// `POST question`. The agent then waits in [`Self::input`]. People are not
    /// told of a job's question: the dynamic step that started the job reads it
    /// from the run, and asks them only when its planner has no answer.
    pub async fn question(&self, run_id: &str, question: &str, options: Option<Vec<String>>) -> Result<Value> {
        let run = self.run(run_id).await?;
        self.runs.unset_state(run_id, &[ANSWER.to_owned()]).await?;
        self.runs.patch(run_id, state(QUESTION, json!({ "question": question, "options": options }))).await?;
        if run.kind != RunKind::Job && !run.state.contains_key("_slack_ask_context_ts") {
            let at = Suspension {
                run_id,
                step_id: run.current_step.as_deref().unwrap_or_default(),
                visit: 1,
                token: 0,
                replayed: false,
                state: &run.state,
            };
            let addon = ChatAddon { slack_notifications: true, ..ChatAddon::default() };
            let sent = self.notifier.questions(at, &addon, &[question.to_owned()]).await;
            if !sent.is_empty() {
                let sent = sent.into_iter().map(|(key, value)| (format!("state.{key}"), value));
                self.runs.patch(run_id, sent.collect()).await?;
            }
        }
        Ok(json!({ "run_id": run_id, "status": "question_stored" }))
    }

    /// `GET input`: a long poll for the answer. `None` = none came in time
    /// (408, "No answer received within the timeout period").
    pub async fn input(&self, run_id: &str) -> Result<Option<Value>> {
        let deadline = Instant::now() + LONG_POLL;
        loop {
            if let Some(answer) = self.run(run_id).await?.state.get(ANSWER).filter(|a| !a.is_null()) {
                self.runs.unset_state(run_id, &[ANSWER.to_owned()]).await?;
                return Ok(Some(json!({ "answer": answer })));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    /// `POST reply`: a person's answer.
    pub async fn reply(&self, run_id: &str, answer: &str) -> Result<Value> {
        self.run(run_id).await?;
        // The question first: the agent may ask the next one as soon as it has
        // the answer.
        self.runs.unset_state(run_id, &[QUESTION.to_owned()]).await?;
        self.runs.patch(run_id, state(ANSWER, answer.into())).await?;
        Ok(json!({ "run_id": run_id, "status": "answer_delivered" }))
    }

    /// `POST progress`: a line for people, or a `__signal__:{json}`.
    pub async fn progress(&self, run_id: &str, message: &str) -> Result<Value> {
        let run = self.run(run_id).await?;
        let step = run.current_step.as_deref().unwrap_or("_unscoped");
        let signal = message.split_once(':').filter(|(name, _)| name.starts_with("__"));
        let status = match signal {
            Some((name, body)) => match serde_json::from_str(body) {
                Ok(body) => self.signal(&run, step, name, &body).await?,
                Err(_) => "sentinel_ignored",
            },
            None if message.starts_with("__") => "sentinel_ignored",
            None => {
                let notes = Notes::new(Arc::clone(&self.runs), run_id, step);
                notes.add(message).await;
                notes.flush().await;
                "progress_stored"
            }
        };
        Ok(json!({ "run_id": run_id, "status": status }))
    }

    async fn signal(&self, run: &Run, step: &str, name: &str, body: &Value) -> Result<&'static str> {
        let list = |key: &str, change: &dyn Fn(&mut Vec<Value>)| {
            let mut active = run.state.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
            change(&mut active);
            state(key, active.into())
        };
        let started = |key: &str, what: &Value| {
            list(key, &|active| active.extend(Some(what).filter(|w| carrier_expr::truthy(w)).cloned()))
        };
        let ended = |key: &str, what: &Value| {
            list(key, &|active| {
                if let Some(at) = active.iter().position(|a| a == what) {
                    active.remove(at);
                }
            })
        };
        let (status, fields) = match name {
            "__token__" => ("token_updated", state(&format!("{}{step}", live::LIVE_TOKEN_USAGE), body.clone())),
            "__mcp_start__" => ("mcp_started", started(SERVERS, &body["server"])),
            "__mcp_end__" => ("mcp_ended", ended(SERVERS, &body["server"])),
            "__tool_start__" => ("tool_started", started(TOOLS, &body["tool"])),
            "__tool_end__" => ("tool_ended", ended(TOOLS, &body["tool"])),
            "__mcp_clear__" => {
                let mut fields = state(SERVERS, json!([]));
                fields.extend(state(TOOLS, json!([])));
                ("mcp_cleared", fields)
            }
            _ => return Ok("sentinel_ignored"),
        };
        self.runs.patch(&run.id, fields).await?;
        Ok(status)
    }
}

#[cfg(test)]
#[path = "callbacks_tests.rs"]
mod tests;
