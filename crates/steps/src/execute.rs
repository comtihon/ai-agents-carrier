use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, WorkflowDefinition};
use carrier_core::ports::{CodingService, CodingTask, RunListener};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::effects::{EffectKey, Effects};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// State key mapping `conversation_id` names to conversations of the run.
const CONVERSATIONS: &str = "_conv_map";

/// `execute`: a coding task in OpenHands.
pub struct Execute {
    service: Option<Arc<dyn CodingService>>,
    effects: Effects,
}

impl Execute {
    /// `service`: `None` when OpenHands is not configured.
    pub fn new(service: Option<Arc<dyn CodingService>>, effects: Effects) -> Self {
        Self { service, effects }
    }
}

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default, deserialize_with = "fields::text")]
    repo_template: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    instructions_template: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    branch_template: Option<String>,
    /// Name under which several steps share one conversation.
    #[serde(default, deserialize_with = "fields::text")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "fields::flag")]
    stop_on_failure: bool,
}

#[async_trait]
impl StepType for Execute {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "execute", label: "Execute", integration: None, trigger: false }
    }

    fn implicit_reads(&self, _: &Step, _: &WorkflowDefinition) -> Option<Vec<String>> {
        Some(vec!["repo".into(), "plan".into()])
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(ExecuteNode {
            output: Output::or(step, format!("{}_result", step.id)),
            config: step.parse()?,
            service: self.service.clone(),
            effects: self.effects.clone(),
        }))
    }
}

struct ExecuteNode {
    output: Output,
    config: Config,
    service: Option<Arc<dyn CodingService>>,
    effects: Effects,
}

#[async_trait]
impl Node for ExecuteNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        let Some(service) = &self.service else {
            return self.output.done("OpenHands not configured");
        };
        match self.execute(&**service, &ctx).await {
            Ok(outcome) => Ok(outcome),
            Err(error) if self.config.stop_on_failure => Err(NodeError::from(error)),
            Err(error) => self.output.failed(&ctx, error),
        }
    }
}

/// Looks in a row that may fail before a task is given up.
const TOLERATED_FAILURES: u32 = 5;

/// Scratch of the step while the conversation works.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Working {
    conversation: String,
    repo: String,
    branch: Option<String>,
    until: DateTime<Utc>,
    /// Looks that failed in a row.
    failures: u32,
}

impl ExecuteNode {
    async fn execute(&self, service: &dyn CodingService, ctx: &NodeContext) -> Result<NodeOutcome> {
        let working = ctx.scratch.as_ref().and_then(|s| Working::deserialize(s).ok());
        let pace = service.pace();
        let Some(mut working) = working else {
            // Not looked at yet: a conversation that goes on may still show
            // the end of its previous task.
            let working = self.start(service, ctx, pace.limit).await?;
            return Ok(NodeOutcome::again(pace.poll, json!(working)));
        };
        let task = CodingTask { repo: working.repo.clone(), branch: working.branch.clone(), ..CodingTask::default() };
        match service.look(&working.conversation, &task).await {
            Ok(Some(result)) => return Ok(NodeOutcome::Done(self.finished(ctx, &working.conversation, result))),
            Ok(None) => working.failures = 0,
            Err(error) if error.is_transient() && working.failures < TOLERATED_FAILURES => working.failures += 1,
            Err(error) => return Err(error),
        }
        let left = (working.until - Utc::now()).to_std().unwrap_or_default();
        if left.is_zero() {
            let (id, limit) = (&working.conversation, pace.limit.as_secs());
            return Err(Error::Upstream(format!("OpenHands conversation {id} did not finish within {limit}s")));
        }
        Ok(NodeOutcome::again(pace.poll.min(left), json!(working)))
    }

    /// Give the task out.
    async fn start(&self, service: &dyn CodingService, ctx: &NodeContext, limit: Duration) -> Result<Working> {
        let state = &ctx.state;
        let known = match &self.config.conversation_id {
            Some(name) => state.get(CONVERSATIONS).and_then(|map| map.get(name)),
            None => state.get(&self.own_key()),
        };
        let task = CodingTask {
            repo: template::text(self.config.repo_template.as_deref().unwrap_or("{repo}"), state),
            instructions: template::text(self.config.instructions_template.as_deref().unwrap_or("{plan}"), state),
            branch: self.config.branch_template.as_deref().map(|t| template::text(t, state)),
            conversation_id: known.and_then(Value::as_str).map(str::to_owned),
        };
        // Recorded at once: a crash before the first look is committed must
        // not give the task out twice.
        let start = async { service.start(&task).await.map(Value::String) };
        let started = self.effects.once(&EffectKey::of(ctx, "conversation"), start).await?;
        Ok(Working {
            conversation: started.as_str().unwrap_or_default().to_owned(),
            repo: task.repo,
            branch: task.branch,
            until: TimeDelta::from_std(limit)
                .ok()
                .and_then(|l| Utc::now().checked_add_signed(l))
                .unwrap_or(DateTime::<Utc>::MAX_UTC),
            failures: 0,
        })
    }

    fn own_key(&self) -> String {
        format!("_openhands_conv_{}", self.output.step)
    }

    fn finished(&self, ctx: &NodeContext, conversation: &str, result: Value) -> Object {
        let mut update = self.output.update(result);
        update.insert(self.own_key(), conversation.into());
        if let Some(name) = &self.config.conversation_id {
            let mut shared = ctx.state.get(CONVERSATIONS).and_then(Value::as_object).cloned().unwrap_or_default();
            shared.insert(name.clone(), conversation.into());
            update.insert(CONVERSATIONS.into(), shared.into());
        }
        update
    }
}

/// Closes the shared conversations of a run that is over.
pub struct ConversationCleanup {
    service: Arc<dyn CodingService>,
}

impl ConversationCleanup {
    pub fn new(service: Arc<dyn CodingService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl RunListener for ConversationCleanup {
    async fn ended(&self, run: &Run) -> Result<()> {
        let shared = run.state.get(CONVERSATIONS).and_then(Value::as_object);
        for (name, conversation) in shared.into_iter().flatten() {
            let Some(conversation) = conversation.as_str() else { continue };
            if let Err(error) = self.service.close(conversation).await {
                tracing::warn!(run = run.id, name, conversation, %error, "cannot close an OpenHands conversation");
            }
        }
        Ok(())
    }
}
