//! One attempt at a job, as its agent sees it.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::failure::AgentError;
use carrier_agents::setup::access::AccessMap;
use carrier_agents::step::{AgentCall, AgentConfig, AgentExecutor, Answer, Origin, WorkflowScope};
use carrier_core::model::Run;
use carrier_core::ports::RunListener;
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;

use crate::dag::{output_fields, required_fields, Launch, Scope};
use crate::ledger::Account;
use crate::outcome::{JobOutcome, Spent};
use crate::text::clip;

/// Input key with the answers to the job's questions.
const ANSWERS: &str = "clarification_context";

/// What an agent is given for one attempt. The attempt is a run of its own.
#[derive(Debug, Clone)]
pub struct JobTask {
    pub parent_run_id: String,
    /// Whom its tokens are counted for.
    pub account: Account,
    pub run_id: String,
    pub job_id: String,
    pub attempt: u32,
    /// The job as an agent step.
    pub step: Step,
    pub input: Object,
    pub workflow: WorkflowScope,
    /// Limits of the agent's MCP servers, outermost first.
    pub mcp_access: Vec<AccessMap>,
    pub data_sources: BTreeMap<String, Vec<String>>,
    /// Where an earlier attempt stopped; this one goes on from there.
    pub checkpoint: Option<Value>,
    /// Since when the step waits for quota, if it does: its place in queues.
    pub since: Option<DateTime<Utc>>,
    /// An earlier process had this attempt already.
    pub recovered: bool,
}

/// Lets an agent work on jobs.
#[async_trait]
pub trait JobAgent: Send + Sync {
    /// Work until the attempt has ended. `None` = `cancel` fired. Dropping the
    /// future must leave the agent as it is, so that a call with
    /// [`JobTask::recovered`] finds it.
    async fn work(&self, task: &JobTask, cancel: &CancellationToken) -> Option<JobOutcome>;

    /// Tell the working agent something; `urgent` cuts its turn short.
    fn tell(&self, run_id: &str, text: &str, urgent: bool);

    /// What it was told but never took.
    fn unread(&self, run_id: &str) -> Vec<String>;

    /// Stop what still runs for an attempt. Its files stay.
    async fn stop(&self, run_id: &str);

    /// The attempt is over for good; `run` has its final status.
    async fn ended(&self, run: &Run);
}

impl JobTask {
    pub(crate) fn new(scope: &Scope, workflow: &WorkflowScope, launch: &Launch) -> Result<Self> {
        let Launch { job, attempt, child_run_id, payload } = launch;
        let config = &scope.config;
        let same = |fields: &mut dyn Iterator<Item = &str>| -> Object {
            fields.map(|field| (field.to_owned(), field.into())).collect()
        };
        let mut step = json!({
            "id": job.id,
            "type": "langgraph-agent",
            "agent_id": job.agent_id,
            "input_mapping": same(&mut payload.keys().map(String::as_str).filter(|key| *key != ANSWERS)),
            "output_mapping": same(&mut output_fields(job, scope.wants_solution)),
            "success_criteria": { "required": required_fields(job.category) },
        });
        let own = config.agent(&job.agent_id).and_then(|agent| agent.github_repositories.as_ref());
        if let Some(own) = own {
            // Without the App that writes: it is for the step's repositories.
            step["github_repositories"] = json!(own);
        } else if !config.github_repositories.is_empty() {
            step["github_repositories"] = json!(config.github_repositories);
            step["github_fallback_app"] = json!(config.github_fallback_app);
        }
        if config.github_read_only {
            step["github_read_only"] = true.into();
        }
        if let Some(agent) = config.agent(&job.agent_id) {
            step["runtime"] = json!(agent.runtime);
            step["addons"] = json!(agent.addons);
        }
        if let Some(volume) = &config.shared_volume {
            step["pvc_mount_point"] = json!(volume.mount_point);
            step["pvc_name"] = json!(format!("pvc-{}", clip(&scope.run_id, 12)));
            step["pvc_ttl"] = json!(volume.ttl);
        }
        let step = serde_json::from_value(step).map_err(|e| Error::Internal(format!("job '{}': {e}", job.id)))?;
        Ok(Self {
            parent_run_id: scope.run_id.clone(),
            account: scope.account.clone(),
            run_id: child_run_id.clone(),
            job_id: job.id.clone(),
            attempt: *attempt,
            step,
            input: payload.clone(),
            workflow: workflow.clone(),
            mcp_access: config.access_of(&job.agent_id)?,
            data_sources: config.grants(&job.datasources),
            checkpoint: None,
            since: None,
            recovered: false,
        })
    }
}

/// The agents of the deployment, wherever they run.
pub struct DeployedAgents {
    pub executor: AgentExecutor,
    /// Free what the agents of a run held; told about every attempt that ends.
    pub cleanup: Vec<Arc<dyn RunListener>>,
}

impl DeployedAgents {
    async fn call(&self, task: &JobTask, cancel: &CancellationToken) -> Result<Answer, AgentError> {
        let config = AgentConfig::of(&task.step)?;
        let policy = config.policy(&task.job_id, None)?;
        let task_id = format!("{}_{}", task.run_id, task.job_id);
        let mut state = task.input.clone();
        let answers = state.shift_remove(ANSWERS);
        let call = AgentCall {
            run_id: &task.run_id,
            step_id: &task.job_id,
            task_id: &task_id,
            visit: 1,
            workflow: &task.workflow,
            config: &config,
            policy: &policy,
            state: &state,
            origin: Origin {
                recovered: task.recovered,
                checkpoint: task.checkpoint.clone(),
                answers,
                // The job's notes say so already.
                quota_restored: false,
                since: task.since,
            },
            mcp_access: task.mcp_access.clone(),
            data_sources: task.data_sources.clone(),
        };
        loop {
            match self.executor.execute(&call, cancel).await? {
                Answer::Again { after } => tokio::select! {
                    () = tokio::time::sleep(after) => {}
                    () = cancel.cancelled() => return Err(AgentError::Cancelled),
                },
                answer => return Ok(answer),
            }
        }
    }
}

fn outcome_of(result: Result<Answer, AgentError>) -> Option<JobOutcome> {
    Some(match result {
        Ok(Answer::Done(output)) => JobOutcome::finished(output),
        Ok(Answer::Questions { questions, checkpoint }) => JobOutcome::asks(questions, checkpoint),
        Ok(Answer::Detached { .. } | Answer::Again { .. }) => {
            JobOutcome::failed("the agent's runtime reports results to a workflow step only; use another runtime")
        }
        Err(AgentError::Cancelled) => return None,
        Err(AgentError::Limited { key, limit }) => {
            let spent = Some(Spent { key, limit: (*limit).clone() });
            JobOutcome { spent, ..JobOutcome::failed(limit.message) }
        }
        Err(AgentError::Unmet(unmet)) => {
            let error = if unmet.rejected {
                format!("quality gate rejected the output: {}", unmet.reason)
            } else {
                unmet.reason
            };
            let mut output = unmet.mapped;
            if let Some(reply) = unmet.reply {
                output.entry("result").or_insert_with(|| reply.into());
            }
            let output = Some(output).filter(|output| !output.is_empty());
            JobOutcome { output, needs_human: unmet.needs_human, ..JobOutcome::failed(error) }
        }
        Err(AgentError::Other(error)) => JobOutcome::failed(error.to_string()),
    })
}

#[async_trait]
impl JobAgent for DeployedAgents {
    async fn work(&self, task: &JobTask, cancel: &CancellationToken) -> Option<JobOutcome> {
        outcome_of(self.call(task, cancel).await)
    }

    fn tell(&self, run_id: &str, text: &str, urgent: bool) {
        self.executor.desk.inbox.send(run_id, text, urgent);
    }

    fn unread(&self, run_id: &str) -> Vec<String> {
        self.executor.desk.inbox.take(run_id)
    }

    async fn stop(&self, run_id: &str) {
        for runtime in self.executor.runtimes.all() {
            if let Err(error) = runtime.cleanup(run_id).await {
                tracing::warn!(run = run_id, runtime = ?runtime.kind(), %error, "could not stop a job's agent");
            }
        }
    }

    async fn ended(&self, run: &Run) {
        for listener in &self.cleanup {
            if let Err(error) = listener.ended(run).await {
                tracing::warn!(run = run.id, %error, "could not free what a job held");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use carrier_agents::failure::Unmet;

    use super::*;
    use crate::outcome::OutcomeStatus;

    fn unmet(rejected: bool, mapped: Value) -> AgentError {
        AgentError::from(Unmet {
            message: "[step 'a'] agent failed: no permission".into(),
            reason: "no permission".into(),
            mapped: mapped.as_object().unwrap().clone(),
            needs_human: !rejected,
            reply: None,
            rejected,
        })
    }

    #[test]
    fn what_the_agent_step_says_becomes_an_outcome() {
        let failed = outcome_of(Err(unmet(false, json!({})))).unwrap();
        assert_eq!((failed.status, failed.needs_human, failed.output), (OutcomeStatus::Failed, true, None));
        assert_eq!(failed.error.as_deref(), Some("no permission"));

        let mut silent = *match unmet(false, json!({})) {
            AgentError::Unmet(unmet) => unmet,
            other => panic!("{other}"),
        };
        silent.reply = Some("The runner has no disk left.".into());
        let failed = outcome_of(Err(silent.into())).unwrap();
        assert_eq!(json!(failed.output), json!({"result": "The runner has no disk left."}));

        let rejected = outcome_of(Err(unmet(true, json!({ "verdict": "fail" })))).unwrap();
        assert_eq!(rejected.error.as_deref(), Some("quality gate rejected the output: no permission"));
        assert!(rejected.turned_down());

        let asks = outcome_of(Ok(Answer::Questions { questions: vec!["Which?".into()], checkpoint: None })).unwrap();
        assert_eq!((asks.status, asks.questions), (OutcomeStatus::NeedsInput, vec!["Which?".to_owned()]));
        assert_eq!(outcome_of(Err(AgentError::Cancelled)), None);
    }
}
