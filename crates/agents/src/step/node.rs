use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::interrupt::{Resume, Waiting};
use carrier_core::model::{RunPause, WorkflowDefinition};
use carrier_core::ports::{Notifier, Suspension};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use serde::{Deserialize, Serialize};

use super::{new_task_id, AgentCall, AgentConfig, Answer, Origin, Queued, QueuedExecutor, WorkflowScope};
use crate::failure::AgentError;
use crate::outcome::OutputPolicy;

/// `langgraph-agent`, `claude-agent`: an agent does a task.
pub struct AgentStep {
    executor: QueuedExecutor,
    notifier: Arc<dyn Notifier>,
}

impl AgentStep {
    pub fn new(executor: QueuedExecutor, notifier: Arc<dyn Notifier>) -> Self {
        Self { executor, notifier }
    }
}

#[async_trait]
impl StepType for AgentStep {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "langgraph-agent", label: "Agent", integration: None, trigger: false }
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["claude-agent"]
    }

    fn traits(&self) -> Traits {
        Traits { multi_route: true, ..Traits::default() }
    }

    fn implicit_reads(&self, step: &Step, _: &WorkflowDefinition) -> Option<Vec<String>> {
        let config = AgentConfig::of(step).ok()?;
        let own_task = config.user_template.is_some_and(|t| !t.is_empty());
        // Without either the agent gets the whole state.
        let named = own_task || !config.input_mapping.is_empty();
        named.then(|| config.input_mapping.into_iter().map(|(key, _)| key).chain(["project_id".into()]).collect())
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config = AgentConfig::of(step)?;
        Ok(Arc::new(AgentNode {
            policy: config.policy(&step.id, step.output_key.as_deref())?,
            config,
            error_key: step.output_key_or_id().to_owned(),
            max_attempts: step.retry.as_ref().map_or(1, |r| r.max_attempts),
            workflow: WorkflowScope::of(ctx.workflow),
            executor: self.executor.clone(),
            notifier: Arc::clone(&self.notifier),
        }))
    }
}

struct AgentNode {
    config: AgentConfig,
    policy: OutputPolicy,
    /// Where `ignore_errors` reports.
    error_key: String,
    max_attempts: u32,
    workflow: WorkflowScope,
    executor: QueuedExecutor,
    notifier: Arc<dyn Notifier>,
}

/// What a waiting step needs to go on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Scratch {
    /// [`AgentCall::task_id`].
    task: Option<String>,
    /// Open questions; the answers come by their index.
    questions: Vec<String>,
    /// Question → answer of all rounds so far.
    answers: Object,
    checkpoint: Option<Value>,
    /// What the step waited for until the quota came back.
    pause: Option<RunPause>,
    quota_restored: bool,
}

impl Scratch {
    fn answered(&mut self, answers: Object) {
        for (key, answer) in answers {
            let question = key.parse().ok().and_then(|at: usize| self.questions.get(at)).cloned();
            self.answers.insert(question.unwrap_or(key), answer);
        }
        self.questions.clear();
    }
}

#[async_trait]
impl Node for AgentNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let mut scratch: Scratch =
            ctx.scratch.as_ref().and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default();
        let mut reported = None;
        match Resume::of(&ctx)? {
            None => {}
            Some(Resume::Answers { answers }) => scratch.answered(answers),
            Some(Resume::QuotaAvailable) => scratch.quota_restored = true,
            Some(Resume::AgentOutput { output }) => reported = Some(output),
            Some(Resume::Decision(_) | Resume::AgentFailed { .. }) => {
                return Err(NodeError::Fatal(format!("step '{}' does not wait for a decision", ctx.node)));
            }
        }
        let task_id = match scratch.task.clone() {
            Some(id) => id,
            None => {
                let id = scratch.task.insert(new_task_id(&ctx.run_id, &ctx.node)).clone();
                if ctx.resume.is_none() {
                    // Committed before anything is started under this name: an
                    // execution that takes over looks for it.
                    return Ok(NodeOutcome::again(Duration::ZERO, json!(scratch)));
                }
                id
            }
        };
        let before = scratch.pause.clone();
        let call = AgentCall {
            run_id: &ctx.run_id,
            step_id: &ctx.node,
            task_id: &task_id,
            visit: ctx.visit,
            workflow: &self.workflow,
            config: &self.config,
            policy: &self.policy,
            state: &ctx.state,
            origin: Origin {
                recovered: ctx.recovered,
                checkpoint: scratch.checkpoint.clone(),
                answers: Some(&scratch.answers).filter(|a| !a.is_empty()).map(|a| json!(a)),
                quota_restored: scratch.quota_restored,
                since: before.as_ref().map(|b| b.since),
            },
            mcp_access: Vec::new(),
            data_sources: BTreeMap::new(),
        };
        let result = match reported {
            Some(output) => self.executor.conclude(&call, output).await.map(Queued::Answer),
            None => self.executor.execute(&call, before.as_ref(), &ctx.cancel).await,
        };
        match result {
            Ok(Queued::Answer(Answer::Done(update))) => Ok(NodeOutcome::Done(update)),
            Ok(Queued::Answer(Answer::Again { after })) => Ok(NodeOutcome::again(after, json!(scratch))),
            Ok(Queued::Answer(Answer::Questions { questions, checkpoint })) => {
                let update = self.notifier.questions(Suspension::of(&ctx), &self.config.chat, &questions).await;
                let questions_of = questions.clone();
                let scratch =
                    Scratch { questions: questions_of, checkpoint, pause: None, quota_restored: false, ..scratch };
                Ok(Waiting::Questions(questions).suspend_with(update, Some(json!(scratch))))
            }
            Ok(Queued::Answer(Answer::Detached { agent_url })) => {
                Ok(Waiting::Agent { agent_url }.suspend_with(Object::new(), Some(json!(scratch))))
            }
            Ok(Queued::Wait(pause)) => {
                scratch.pause = Some((*pause).clone());
                scratch.quota_restored = false;
                Ok(Waiting::Quota(*pause).suspend_with(Object::new(), Some(json!(scratch))))
            }
            Err(error) => self.failed(&ctx, error),
        }
    }
}

impl AgentNode {
    fn failed(&self, ctx: &NodeContext, error: AgentError) -> Result<NodeOutcome, NodeError> {
        let message = error.to_string();
        let (mapped, rejection) = match error {
            AgentError::Unmet(unmet) => (unmet.mapped, unmet.rejected.then_some(unmet.reason)),
            // The run is stopping: nobody reads this.
            AgentError::Cancelled => return Err(NodeError::Fatal(message)),
            AgentError::Other(error) if error.is_transient() && ctx.attempt < self.max_attempts => {
                return Err(NodeError::transient(error));
            }
            AgentError::Other(_) | AgentError::Limited { .. } => (Object::new(), None),
        };
        tracing::warn!(run = ctx.run_id, step = ctx.node, error = message, "agent step failed");
        // What the agent did produce stays visible.
        let mut update = mapped;
        if self.config.ignore_errors {
            let mut report = json!({ "error": message, "ok": false });
            if let Some(reason) = rejection {
                report["meta_llm_rejection"] = reason.into();
            }
            update.insert(self.error_key.clone(), report);
            return Ok(NodeOutcome::SoftFailed { update, error: message });
        }
        update.insert("error".into(), message.clone().into());
        if let Some(reason) = rejection {
            update.insert("_meta_llm_rejection".into(), reason.into());
        }
        Ok(NodeOutcome::Failed { update, error: message })
    }
}
