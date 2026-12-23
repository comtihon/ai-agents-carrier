use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{Run, WorkflowDefinition};
use carrier_core::ports::{CodingService, CodingTask, RunListener};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use serde::Deserialize;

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
            Ok(update) => Ok(NodeOutcome::Done(update)),
            Err(error) if self.config.stop_on_failure => Err(NodeError::from(error)),
            Err(error) => self.output.failed(&ctx, error),
        }
    }
}

impl ExecuteNode {
    async fn execute(&self, service: &dyn CodingService, ctx: &NodeContext) -> Result<Object> {
        let state = &ctx.state;
        let own_key = format!("_openhands_conv_{}", self.output.step);
        let known = match &self.config.conversation_id {
            Some(name) => state.get(CONVERSATIONS).and_then(|map| map.get(name)),
            None => state.get(&own_key),
        };
        let task = CodingTask {
            repo: template::text(self.config.repo_template.as_deref().unwrap_or("{repo}"), state),
            instructions: template::text(self.config.instructions_template.as_deref().unwrap_or("{plan}"), state),
            branch: self.config.branch_template.as_deref().map(|t| template::text(t, state)),
            conversation_id: known.and_then(Value::as_str).map(str::to_owned),
        };
        // Recorded before waiting: after a crash the step goes on with the
        // conversation it already gave the task to.
        let start = async { service.start(&task).await.map(Value::String) };
        let started = self.effects.once(&EffectKey::of(ctx, "conversation"), start).await?;
        let conversation = started.as_str().unwrap_or_default();
        let result = service.wait(conversation, &task).await?;

        let mut update = self.output.update(result);
        update.insert(own_key, conversation.into());
        if let Some(name) = &self.config.conversation_id {
            let mut shared = state.get(CONVERSATIONS).and_then(Value::as_object).cloned().unwrap_or_default();
            shared.insert(name.clone(), conversation.into());
            update.insert(CONVERSATIONS.into(), shared.into());
        }
        Ok(update)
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
