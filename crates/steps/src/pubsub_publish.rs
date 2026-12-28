use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{PublishRequest, PublishSpec, Publisher, TopicPolicy};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext};
use serde::Deserialize;

use crate::effects::{EffectKey, Effects};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Renders and sends [`PublishSpec`]s to the topics the deployment allows.
#[derive(Clone)]
pub struct TopicPublisher {
    publisher: Option<Arc<dyn Publisher>>,
    policy: TopicPolicy,
}

impl TopicPublisher {
    /// `publisher`: `None` when Pub/Sub is not configured.
    pub fn new(publisher: Option<Arc<dyn Publisher>>, policy: TopicPolicy) -> Self {
        Self { publisher, policy }
    }

    /// Render `spec` against `state` and publish it; `{message_id, topic}`.
    pub async fn publish(&self, spec: &PublishSpec, state: &Object) -> Result<Value> {
        let project = spec.project_id.as_deref().map(|p| template::text(p, state));
        let topic = self.policy.resolve(&template::text(&spec.topic, state), project.as_deref())?;
        let data = match spec.data.as_ref().map(|data| template::deep(data, state)) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(text)) => text.into_bytes(),
            Some(other) => other.to_string().into_bytes(),
        };
        let attributes = spec.attributes.iter().flatten().filter(|(_, value)| !value.is_null());
        let attributes = attributes.map(|(name, value)| {
            let value = match value {
                Value::String(text) => template::text(text, state),
                other => carrier_expr::python_str(other),
            };
            (name.clone(), value)
        });
        let publisher = self
            .publisher
            .as_ref()
            .ok_or_else(|| Error::Invalid("Pub/Sub is not configured on this backend (PUBSUB_ENABLED)".into()))?;
        let message_id = publisher
            .publish(PublishRequest {
                topic: topic.clone(),
                data,
                attributes: attributes.collect(),
                timeout: spec.timeout_seconds.map_or(DEFAULT_TIMEOUT, Duration::from_secs_f64),
            })
            .await?;
        Ok(json!({ "message_id": message_id, "topic": topic }))
    }
}

/// `pubsub_publish`: one message to one topic.
pub struct PubsubPublish {
    publisher: TopicPublisher,
    effects: Effects,
}

impl PubsubPublish {
    pub fn new(publisher: TopicPublisher, effects: Effects) -> Self {
        Self { publisher, effects }
    }
}

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(flatten)]
    spec: PublishSpec,
    #[serde(default, deserialize_with = "fields::flag")]
    ignore_errors: bool,
}

#[async_trait]
impl StepType for PubsubPublish {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "pubsub_publish", label: "Pub/Sub Publish", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        config.spec.validate().map_err(|e| Error::Invalid(format!("step '{}': {e}", step.id)))?;
        Ok(Arc::new(PublishNode {
            output: Output::of(step),
            config,
            publisher: self.publisher.clone(),
            effects: self.effects.clone(),
        }))
    }
}

struct PublishNode {
    output: Output,
    config: Config,
    publisher: TopicPublisher,
    effects: Effects,
}

#[async_trait]
impl Node for PublishNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        let publish = self.publisher.publish(&self.config.spec, &ctx.state);
        match self.effects.once(&EffectKey::of(&ctx, "publish"), publish).await {
            Ok(sent) => self.output.done(sent),
            Err(error) if self.config.ignore_errors => {
                let value = json!({ "error": error.to_string() });
                self.output.soft_failed(&ctx, error, value)
            }
            Err(error) => self.output.failed(&ctx, error),
        }
    }
}
