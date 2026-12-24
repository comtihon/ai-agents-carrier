use carrier_core::step::Step;
use carrier_core::Result;
use serde::Deserialize;

use super::EventTrigger;
use crate::fields;

/// `http`: starts a run when something posts to the workflow's webhook.
pub const HTTP: EventTrigger = EventTrigger::payload("http", "HTTP Trigger", None, "trigger_payload", |step| {
    HttpTriggerConfig::of(step).map(drop)
});

/// How the webhook endpoint authenticates a caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpAuthMode {
    #[default]
    Hmac,
    Bearer,
    /// Either of them.
    Any,
}

/// What the webhook route needs to know about an `http` step. Holds secrets,
/// hence no `Debug`.
#[derive(Clone, Deserialize)]
pub struct HttpTriggerConfig {
    #[serde(default, deserialize_with = "fields::keyword")]
    pub auth_mode: HttpAuthMode,
    /// `None` = the deployment's `WEBHOOK_SECRET`.
    #[serde(default, deserialize_with = "fields::text")]
    pub webhook_secret: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    signature_header: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    pub bearer_token: Option<String>,
}

impl HttpTriggerConfig {
    pub fn of(step: &Step) -> Result<Self> {
        step.parse()
    }

    pub fn signature_header(&self) -> &str {
        self.signature_header.as_deref().unwrap_or("X-Webhook-Signature")
    }
}
