use carrier_core::step::Step;
use carrier_core::{Error, Result, Value};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{render_request, EventTrigger};
use crate::fields;

/// `pubsub`: starts a run for each message on a topic.
pub const PUBSUB: EventTrigger = EventTrigger::payload("pubsub", "Pub/Sub Trigger", None, "trigger_payload", |step| {
    PubsubConfig::of(step)?.validate(step)
});

/// What the subscriber needs to know about a `pubsub` step. `None` fields come
/// from the named event, then from the deployment.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PubsubConfig {
    #[serde(default, deserialize_with = "fields::text")]
    pub topic: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    event: Option<String>,
    /// Older spelling of `event`.
    #[serde(default, deserialize_with = "fields::text")]
    datasource: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    pub subscription: Option<String>,
    /// JSON Schema; messages that do not match start no run.
    #[serde(default)]
    pub schema: Option<Value>,
    #[serde(default, deserialize_with = "fields::text")]
    pub project_id: Option<String>,
    #[serde(default, deserialize_with = "fields::count")]
    pub ack_deadline_seconds: Option<u64>,
    #[serde(default, deserialize_with = "fields::count")]
    pub max_messages: Option<u64>,
    #[serde(default, deserialize_with = "fields::text")]
    request_template: Option<String>,
}

impl PubsubConfig {
    pub fn of(step: &Step) -> Result<Self> {
        step.parse()
    }

    /// The pre-configured event that supplies topic, schema and subscription.
    pub fn event(&self) -> Option<&str> {
        self.event.as_deref().or(self.datasource.as_deref())
    }

    /// The `request` of a run started by `body`.
    pub fn request(&self, body: &Value, now: DateTime<Utc>) -> String {
        self.request_template.as_deref().map_or_else(|| super::as_request(body), |t| render_request(t, now))
    }

    fn validate(&self, step: &Step) -> Result<()> {
        if self.topic.is_none() && self.event().is_none() {
            return Err(Error::Invalid(format!("step '{}' (type=pubsub): needs a `topic` or an `event`", step.id)));
        }
        Ok(())
    }
}
