use std::time::Duration;

use carrier_core::ports::Suspension;
use carrier_core::{Error, Object, Result, Value};
use carrier_net::egress::host_matches;
use carrier_net::mask::mask_value;
use reqwest::Method;
use serde::Deserialize;
use url::Url;

use super::text::render_payload;
use super::{SuspensionNotifier, SLACK_BOT_TOKEN};
use crate::{fields, template};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Run state that remembers the Slack thread approvals of a run are asked in.
const THREAD: &str = "_slack_thread_ts";
const CHANNEL: &str = "_slack_channel";
/// Slack user who gave the previous approval; set by the chat webhook.
const APPROVER: &str = "_slack_approver_id";

/// The `notify` block of a `human_approval` step: an HTTP request of any
/// shape. Every text is a template that also sees `{run_id}`, `{approve_url}`
/// and `{reject_url}`.
#[derive(Clone, Deserialize)]
pub struct NotifySpec {
    pub url: String,
    #[serde(default, deserialize_with = "fields::text")]
    pub method: Option<String>,
    #[serde(default, deserialize_with = "fields::object")]
    pub headers: Object,
    #[serde(default)]
    pub auth: Option<NotifyAuth>,
    #[serde(default)]
    pub payload: Value,
}

/// Credentials of the request; `{slack_bot_token}` stands for the
/// deployment's token.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NotifyAuth {
    Bearer {
        #[serde(default)]
        token: String,
    },
    Basic {
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
    },
}

impl NotifySpec {
    fn method(&self) -> Result<Method> {
        let name = self.method.as_deref().unwrap_or("POST").trim().to_uppercase();
        Method::from_bytes(name.as_bytes()).map_err(|_| Error::Invalid(format!("notify: '{name}' is no HTTP method")))
    }

    /// Checked on save, so a broken block does not leave a run waiting unseen.
    pub fn validate(&self) -> Result<()> {
        if self.url.trim().is_empty() {
            return Err(Error::Invalid("notify: 'url' is required".into()));
        }
        self.method().map(drop)
    }

    fn mentions(&self, word: &str) -> bool {
        let auth = match &self.auth {
            None => false,
            Some(NotifyAuth::Bearer { token }) => token.contains(word),
            Some(NotifyAuth::Basic { username, password }) => username.contains(word) || password.contains(word),
        };
        auth || self.url.contains(word)
            || self.payload.to_string().contains(word)
            || self.headers.values().any(|v| v.to_string().contains(word))
    }
}

pub(super) async fn send(notifier: &SuspensionNotifier, at: Suspension<'_>, spec: &NotifySpec) -> Result<Object> {
    let mut context = notifier.context(at);
    let base = notifier.config.base_url.trim_end_matches('/');
    for verb in ["approve", "reject"] {
        context.insert(format!("{verb}_url"), format!("{base}/api/v1/callbacks/{}/{verb}", at.run_id).into());
    }
    let address = template::text(&spec.url, &context);
    let url = Url::parse(&address).map_err(|e| Error::Invalid(format!("notify: invalid url: {e}")))?;
    let host = url.host_str().unwrap_or_default();
    let is_slack = host_matches(host, &["slack.com"]);

    // The bot token is offered to headers and auth of requests to Slack only.
    // A block that asks for it elsewhere is refused, not sent without it.
    let refused = || Error::Forbidden(format!("notify sends the Slack bot token to {host} — refused"));
    let bot_token = notifier.secrets.get(SLACK_BOT_TOKEN).await?.filter(|t| !t.is_empty());
    let mut credentials = context.clone();
    if is_slack {
        credentials.insert("slack_bot_token".into(), bot_token.clone().unwrap_or_default().into());
    } else if spec.mentions("slack_bot_token") {
        return Err(refused());
    }

    let mut payload = render_payload(&spec.payload, &context, notifier.meta_llm.as_ref()).await;
    let mut request = notifier.http.request(spec.method()?, url.as_str()).timeout(TIMEOUT);
    let mut secrets = String::new();
    for (name, value) in &spec.headers {
        let value = match value {
            Value::String(text) => template::text(text, &credentials),
            other => carrier_expr::python_str(other),
        };
        secrets.push_str(&value);
        request = request.header(name, value);
    }
    match &spec.auth {
        None => {}
        Some(NotifyAuth::Bearer { token }) => {
            let token = template::text(token, &credentials);
            secrets.push_str(&token);
            request = request.bearer_auth(token);
        }
        Some(NotifyAuth::Basic { username, password }) => {
            let (username, password) = (template::text(username, &credentials), template::text(password, &credentials));
            secrets.push_str(&username);
            secrets.push_str(&password);
            request = request.basic_auth(username, Some(password));
        }
    }
    // Also when the token itself was pasted into the block.
    let leaks = |token: &String| [url.as_str(), &secrets, &payload.to_string()].iter().any(|text| text.contains(token));
    if !is_slack && bot_token.as_ref().is_some_and(leaks) {
        return Err(refused());
    }
    if host == "slack.com" && url.path() == "/api/chat.postMessage" {
        join_thread(&mut payload, at.state);
    }

    let response = notifier.http.send(request.json(&mask_value(payload))).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Upstream(format!("notify: HTTP {} from {host}", status.as_u16())));
    }
    let answer: Value = response.json().await.unwrap_or_default();
    let mut update = Object::new();
    if let (Some(true), Some(thread), Some(channel)) =
        (answer["ok"].as_bool(), answer["ts"].as_str(), answer["channel"].as_str())
    {
        update.insert(THREAD.into(), thread.into());
        update.insert(CHANNEL.into(), channel.into());
    } else if is_slack {
        // Slack reports failures with status 200.
        let why = answer["error"].as_str().unwrap_or("no message id in the answer");
        return Err(Error::Upstream(format!("notify: Slack refused the message: {why}")));
    }
    Ok(update)
}

/// Turn a `chat.postMessage` payload into a reply in the run's thread that
/// mentions whoever gave the previous approval.
fn join_thread(payload: &mut Value, state: &Object) {
    let known = |key: &str| state.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
    let (Some(thread), true) = (known(THREAD), payload.is_object()) else { return };
    payload["thread_ts"] = thread.into();
    let Some(approver) = known(APPROVER) else { return };
    let mention = |text: &Value| Value::String(format!("<@{approver}> {}", text.as_str().unwrap_or_default()));
    payload["text"] = mention(&payload["text"]);
    let blocks = payload["blocks"].as_array_mut();
    if let Some(block) = blocks.into_iter().flatten().find(|b| b["type"] == "section" && b["text"].is_object()) {
        block["text"]["text"] = mention(&block["text"]["text"]);
    }
}
