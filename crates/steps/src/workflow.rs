use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{RunStarter, StartRun};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{json, Error, Result, Value};
use carrier_graph::{Node, NodeContext};
use serde::Deserialize;
use uuid::Uuid;

use crate::effects::{EffectKey, Effects};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// `workflow`: starts a run of another workflow and goes on without waiting.
pub struct SubWorkflow {
    runs: Arc<dyn RunStarter>,
    effects: Effects,
}

impl SubWorkflow {
    pub fn new(runs: Arc<dyn RunStarter>, effects: Effects) -> Self {
        Self { runs, effects }
    }
}

#[derive(Debug, Deserialize)]
struct Config {
    workflow_id: String,
    #[serde(default, deserialize_with = "fields::text")]
    input_template: Option<String>,
}

#[async_trait]
impl StepType for SubWorkflow {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "workflow", label: "Sub-Workflow", integration: None, trigger: false }
    }

    fn implicit_reads(&self, _: &Step, _: &WorkflowDefinition) -> Option<Vec<String>> {
        Some(vec!["request".into()])
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        if config.workflow_id.is_empty() {
            return Err(Error::Invalid(format!("step '{}' (type=workflow): needs a `workflow_id`", step.id)));
        }
        Ok(Arc::new(SubWorkflowNode {
            output: Output::or(step, format!("{}_result", step.id)),
            config,
            runs: Arc::clone(&self.runs),
            effects: self.effects.clone(),
        }))
    }
}

struct SubWorkflowNode {
    output: Output,
    config: Config,
    runs: Arc<dyn RunStarter>,
    effects: Effects,
}

#[async_trait]
impl Node for SubWorkflowNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match self.effects.once(&EffectKey::of(&ctx, "start"), self.start(&ctx)).await {
            Ok(started) => self.output.done(started),
            Err(error) => self.output.recorded(&ctx, error),
        }
    }
}

impl SubWorkflowNode {
    async fn start(&self, ctx: &NodeContext) -> Result<Value> {
        let workflow_id = &self.config.workflow_id;
        let token = async { Ok(Uuid::new_v4().to_string().into()) };
        let token = self.effects.once(&EffectKey::of(ctx, "token"), token).await?;
        let request = StartRun {
            workflow_id: workflow_id.clone(),
            user_request: template::text(self.config.input_template.as_deref().unwrap_or("{request}"), &ctx.state),
            // A replay that lost only the child's id is refused as a duplicate.
            trigger_message_id: token.as_str().map(|token| format!("step:{token}")),
            ..StartRun::default()
        };
        let child_run_id = self.runs.start(request).await?;
        Ok(json!({ "child_run_id": child_run_id, "workflow_id": workflow_id, "status": "started" }))
    }
}
