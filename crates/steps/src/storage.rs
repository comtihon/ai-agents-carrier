use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::KeyValueStore;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext};
use serde::Deserialize;

use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// `storage`: the workflow's own values between runs.
pub struct Storage {
    store: Arc<dyn KeyValueStore>,
}

impl Storage {
    /// `store`: entries by workflow id; it masks secrets and limits sizes.
    pub fn new(store: Arc<dyn KeyValueStore>) -> Self {
        Self { store }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    #[default]
    Get,
    Set,
    Delete,
    Keys,
}

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default, deserialize_with = "fields::keyword")]
    action: Action,
    #[serde(default, deserialize_with = "fields::text")]
    key: Option<String>,
    #[serde(default)]
    value: Value,
}

#[async_trait]
impl StepType for Storage {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "storage", label: "Storage", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(StorageNode {
            output: Output::of(step),
            config: step.parse()?,
            workflow_id: ctx.workflow.id.clone(),
            enabled: ctx.workflow.use_storage,
            store: Arc::clone(&self.store),
        }))
    }
}

struct StorageNode {
    output: Output,
    config: Config,
    workflow_id: String,
    enabled: bool,
    store: Arc<dyn KeyValueStore>,
}

#[async_trait]
impl Node for StorageNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match self.access(&ctx.state).await {
            Ok(result) => self.output.done(result),
            Err(error) => self.output.failed(&ctx, error),
        }
    }
}

impl StorageNode {
    async fn access(&self, state: &Object) -> Result<Value> {
        let step = &self.output.step;
        if !self.enabled {
            return Err(Error::Invalid(format!(
                "step '{step}' uses storage but workflow '{}' has it switched off -- enable storage in the workflow \
                 settings first",
                self.workflow_id
            )));
        }
        // The id comes from the compiled workflow, so a step cannot name
        // another workflow's entries.
        let namespace = &self.workflow_id;
        if self.config.action == Action::Keys {
            return Ok(json!(self.store.keys(namespace).await?));
        }
        let key = template::word(self.config.key.as_deref(), state)
            .ok_or_else(|| Error::Invalid(format!("step '{step}' needs a non-empty 'key'")))?;
        match self.config.action {
            // A first run has no state yet: a missing key is `null`, not an error.
            Action::Get => Ok(self.store.get(namespace, &key).await?.unwrap_or_default()),
            Action::Set => {
                let value = template::deep(&self.config.value, state);
                self.store.set(namespace, &key, value, None).await?;
                Ok(json!({ "key": key, "saved": true }))
            }
            Action::Delete => {
                self.store.delete(namespace, &key).await?;
                Ok(json!({ "key": key, "deleted": true }))
            }
            Action::Keys => Err(Error::Internal("`keys` takes no key".into())),
        }
    }
}
