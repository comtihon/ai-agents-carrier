use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::ports::{PublishRequest, Publisher};
use carrier_core::{json, Error, Result, Value};
use carrier_net::gcp::AccessTokens;
use carrier_net::HttpClient;
use reqwest::Method;
use serde::Deserialize;

use crate::shared::http::{exchange, ApiError, ApiResult};
use crate::shared::json::text;

/// The service's address.
pub const PUBSUB_API: &str = "https://pubsub.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/pubsub";
const TIMEOUT: Duration = Duration::from_secs(30);
/// A pull waits for messages on the server, well under this long.
const PULL_TIMEOUT: Duration = Duration::from_secs(120);

/// Calls the Pub/Sub REST API as the service's own Google identity.
#[derive(Clone)]
pub struct PubsubClient {
    http: HttpClient,
    tokens: Arc<dyn AccessTokens>,
    base: String,
}

/// A message as a pull delivers it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Message {
    /// Base64.
    pub data: String,
    pub attributes: BTreeMap<String, String>,
    pub message_id: String,
    pub publish_time: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Received {
    pub ack_id: String,
    pub message: Message,
}

impl PubsubClient {
    /// `base`: [`PUBSUB_API`].
    pub fn new(http: HttpClient, tokens: Arc<dyn AccessTokens>, base: &str) -> Self {
        Self { http, tokens, base: base.trim_end_matches('/').to_owned() }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>, timeout: Duration) -> ApiResult<Value> {
        let token = self.tokens.token(&[SCOPE]).await?;
        let mut request = self.http.request(method, &format!("{}/v1/{path}", self.base)).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let reply = exchange(&self.http, request, timeout).await?;
        if reply.is_success() {
            return Ok(reply.json());
        }
        let why = text(&reply.json()["error"]["message"]);
        let why = if why.is_empty() { reply.excerpt(200) } else { crate::shared::json::cut(&why, 300) };
        Err(ApiError::refused(reply.status, format!("Pub/Sub answered HTTP {} for {path}: {why}", reply.status)))
    }

    /// Create `subscription` on `topic` unless it exists; whether it was
    /// created.
    pub(super) async fn ensure(&self, subscription: &str, topic: &str, ack_deadline: u64) -> Result<bool> {
        match self.call(Method::GET, subscription, None, TIMEOUT).await {
            Ok(_) => return Ok(false),
            Err(error) if error.is(404) => {}
            Err(error) => return Err(error.into()),
        }
        let body = json!({"topic": topic, "ackDeadlineSeconds": ack_deadline});
        match self.call(Method::PUT, subscription, Some(body), TIMEOUT).await {
            Ok(_) => Ok(true),
            // Another process was faster.
            Err(error) if error.is(409) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) async fn remove(&self, subscription: &str) -> Result<()> {
        match self.call(Method::DELETE, subscription, None, TIMEOUT).await {
            Err(error) if !error.is(404) => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Waits for messages; may answer with none.
    pub(super) async fn pull(&self, subscription: &str, max: u64) -> Result<Vec<Received>> {
        #[derive(Default, Deserialize)]
        #[serde(default, rename_all = "camelCase")]
        struct Pulled {
            received_messages: Vec<Received>,
        }
        let path = format!("{subscription}:pull");
        let pulled = self.call(Method::POST, &path, Some(json!({"maxMessages": max})), PULL_TIMEOUT).await?;
        let pulled: Pulled = serde_json::from_value(pulled)
            .map_err(|e| Error::Upstream(format!("Pub/Sub sent a malformed pull: {e}")))?;
        Ok(pulled.received_messages)
    }

    /// `done`: the messages are finished; else they are delivered again.
    pub(super) async fn settle(&self, subscription: &str, ack_ids: &[String], done: bool) -> Result<()> {
        if ack_ids.is_empty() {
            return Ok(());
        }
        let (verb, body) = match done {
            true => ("acknowledge", json!({"ackIds": ack_ids})),
            false => ("modifyAckDeadline", json!({"ackIds": ack_ids, "ackDeadlineSeconds": 0})),
        };
        self.call(Method::POST, &format!("{subscription}:{verb}"), Some(body), TIMEOUT).await?;
        Ok(())
    }
}

#[async_trait]
impl Publisher for PubsubClient {
    async fn publish(&self, request: PublishRequest) -> Result<String> {
        let message = json!({"data": STANDARD.encode(&request.data), "attributes": request.attributes});
        let path = format!("{}:publish", request.topic);
        let sent = self.call(Method::POST, &path, Some(json!({"messages": [message]})), request.timeout).await?;
        let id = text(&sent["messageIds"][0]);
        if id.is_empty() {
            return Err(Error::Upstream(format!("Pub/Sub returned no message id for {}", request.topic)));
        }
        Ok(id)
    }
}
