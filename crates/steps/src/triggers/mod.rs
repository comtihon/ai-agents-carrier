//! Triggers. The scheduler, webhook route and subscriber start runs and seed
//! `trigger_payload` / `trigger_info`; at run time the step only copies them.

mod cron;
mod http;
mod moved_days;
mod pubsub;
mod timing;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use chrono::{DateTime, SecondsFormat, Utc};

pub use cron::{check_schedule, check_time_zone, CronConfig, Misfire, CRON};
pub use http::{HttpAuthMode, HttpTriggerConfig, HTTP};
pub use pubsub::{PubsubConfig, PUBSUB};
pub use timing::Timing;

/// State key the starter of a run puts the event into.
pub const TRIGGER_PAYLOAD: &str = "trigger_payload";
/// State key for how and when the run was triggered.
pub const TRIGGER_INFO: &str = "trigger_info";

/// Any trigger whose run-time part is "put the event into `output_key`".
/// Integrations declare theirs as a constant instead of writing a step type.
#[derive(Debug, Clone)]
pub struct EventTrigger {
    pub info: StepTypeInfo,
    pub default_key: &'static str,
    /// [`TRIGGER_PAYLOAD`] or [`TRIGGER_INFO`].
    pub source: &'static str,
    /// Checks the trigger's own fields on save.
    pub validate: fn(&Step) -> Result<()>,
}

impl EventTrigger {
    /// A trigger that publishes `trigger_payload`.
    pub const fn payload(
        name: &'static str,
        label: &'static str,
        integration: Option<&'static str>,
        default_key: &'static str,
        validate: fn(&Step) -> Result<()>,
    ) -> Self {
        let info = StepTypeInfo { name, label, integration, trigger: true };
        Self { info, default_key, source: TRIGGER_PAYLOAD, validate }
    }

    /// Where `step` puts the event.
    pub fn output_key<'a>(&self, step: &'a Step) -> &'a str {
        step.output_key.as_deref().filter(|k| !k.is_empty()).unwrap_or(self.default_key)
    }
}

#[async_trait]
impl StepType for EventTrigger {
    fn info(&self) -> StepTypeInfo {
        self.info.clone()
    }

    fn traits(&self) -> Traits {
        Traits { trigger: true, uncounted: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        (self.validate)(step)?;
        Ok(Arc::new(PassThrough { output_key: self.output_key(step).to_owned(), source: self.source }))
    }
}

struct PassThrough {
    output_key: String,
    source: &'static str,
}

#[async_trait]
impl Node for PassThrough {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        // A run started by hand has no event and sees an empty one.
        let event = ctx.state.get(self.source).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({}));
        let mut update = Object::new();
        let has_request = ctx.state.get("request").is_some_and(carrier_expr::truthy);
        if self.source == TRIGGER_PAYLOAD && carrier_expr::truthy(&event) && !has_request {
            update.insert("request".into(), Value::String(as_request(&event)));
        }
        update.insert(self.output_key.clone(), event);
        Ok(NodeOutcome::Done(update))
    }
}

fn as_request(event: &Value) -> String {
    match event {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Fill a trigger's `request_template`: only `{now}` and `{date}` are known,
/// because there is no state before a run starts.
pub fn render_request(template: &str, now: DateTime<Utc>) -> String {
    template
        .replace("{now}", &now.to_rfc3339_opts(SecondsFormat::Micros, false))
        .replace("{date}", &now.format("%Y-%m-%d").to_string())
}
