//! Slack's Web API.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{Messaging, SecretSource};
use carrier_core::{json, Error, Result, Value};
use carrier_net::mask::{mask_text, mask_value, masker};
use carrier_net::HttpClient;
use reqwest::Method;

use crate::shared::http::{context, exchange};
use crate::shared::json::{first_text, items, text};

const API: &str = "https://slack.com/api";
const TOKEN: &str = "SLACK_BOT_TOKEN";
const TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Slack as a [`Messaging`] provider. The bot token is read for each call, so
/// a rotated one takes effect without a restart.
pub struct Slack {
    http: HttpClient,
    secrets: Arc<dyn SecretSource>,
    api: String,
}

enum Body {
    /// Every method takes a form.
    Form(Vec<(&'static str, String)>),
    /// `blocks` do not fit into one.
    Json(Value),
}

impl Slack {
    /// `secrets` provides `SLACK_BOT_TOKEN`.
    pub fn new(http: HttpClient, secrets: Arc<dyn SecretSource>) -> Self {
        Self { http, secrets, api: API.into() }
    }

    #[cfg(test)]
    pub(super) fn at(mut self, api: String) -> Self {
        self.api = api;
        self
    }

    async fn call(&self, method: &str, body: Body, timeout: Duration) -> Result<Value> {
        let token = self.secrets.get(TOKEN).await?.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        let token = token.ok_or_else(|| Error::Unavailable(format!("{TOKEN} is not configured on this deployment")))?;
        masker().add(&token);
        let request = self.http.request(Method::POST, &format!("{}/{method}", self.api)).bearer_auth(&token);
        // Whatever a workflow posts, no secret of carrier goes out.
        let request = match body {
            Body::Json(body) => request.json(&mask_value(body)),
            Body::Form(fields) => {
                let fields = fields.into_iter().filter(|(_, v)| !v.is_empty());
                request.form(&fields.map(|(k, v)| (k, mask_text(&v))).collect::<Vec<_>>())
            }
        };
        let reply = exchange(&self.http, request, timeout).await;
        let reply = reply.map_err(|e| context(&format!("Slack {method} failed"), e))?;
        let answer = reply.json();
        if answer["ok"] == true {
            return Ok(answer);
        }
        let code = first_text([&answer["error"], &json!(format!("HTTP {}", reply.status))]);
        let message = format!("Slack {method} returned error '{code}'");
        Err(match code.as_str() {
            "ratelimited" | "internal_error" | "service_unavailable" | "fatal_error" => Error::Unavailable(message),
            _ if reply.status == 429 || reply.status >= 500 => Error::Unavailable(message),
            _ => Error::Upstream(message),
        })
    }
}

fn need(what: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::Invalid(format!("Slack needs a {what}")));
    }
    Ok(())
}

/// A message under neutral names and under Slack's own, for scripts written
/// against either.
fn message(channel: &str, raw: &Value) -> Value {
    let (id, author) = (text(&raw["ts"]), first_text([&raw["user"], &raw["bot_id"]]));
    let thread = Some(text(&raw["thread_ts"])).filter(|t| !t.is_empty());
    json!({
        "id": id, "channel": channel, "text": text(&raw["text"]), "author": author, "thread_id": thread,
        "ts": id, "user": author, "thread_ts": thread,
    })
}

#[async_trait]
impl Messaging for Slack {
    fn name(&self) -> &'static str {
        "slack"
    }

    async fn post(&self, channel: &str, thread: Option<&str>, body: Value) -> Result<String> {
        need("channel", channel)?;
        let Value::Object(body) = body else {
            return Err(Error::Invalid("a Slack message must be an object".into()));
        };
        // Previews turn a one-line notice into a card, so they are opt-in.
        let mut payload = json!({"unfurl_links": false, "unfurl_media": false, "text": ""});
        for (field, value) in body {
            payload[field] = value;
        }
        payload["channel"] = json!(channel);
        if let Some(thread) = thread.filter(|t| !t.is_empty()) {
            payload["thread_ts"] = json!(thread);
        }
        let answer = self.call("chat.postMessage", Body::Json(payload), TIMEOUT).await?;
        Ok(text(&answer["ts"]))
    }

    async fn open_dm(&self, user_id: &str) -> Result<String> {
        need("user id", user_id)?;
        let answer = self.call("conversations.open", Body::Form(vec![("users", user_id.into())]), TIMEOUT).await?;
        let channel = answer["channel"]["id"].as_str().filter(|id| !id.is_empty());
        let channel =
            channel.ok_or_else(|| Error::Upstream("Slack conversations.open returned no channel id".into()))?;
        Ok(channel.to_owned())
    }

    /// Needs the scope `users:read.email`; without it Slack leaves the email out
    /// or refuses.
    async fn email_of(&self, user_id: &str) -> Result<Option<String>> {
        need("user id", user_id)?;
        let answer = self.call("users.info", Body::Form(vec![("user", user_id.into())]), TIMEOUT).await?;
        let email = &answer["user"]["profile"]["email"];
        Ok(email.as_str().filter(|email| !email.is_empty()).map(str::to_owned))
    }

    async fn history(
        &self,
        channel: &str,
        thread: Option<&str>,
        oldest: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Value>> {
        need("channel", channel)?;
        let mut form = vec![("channel", channel.to_owned()), ("oldest", oldest.unwrap_or_default().to_owned())];
        if limit > 0 {
            form.push(("limit", limit.to_string()));
        }
        let method = match thread {
            Some(thread) => {
                need("thread id", thread)?;
                form.push(("ts", thread.to_owned()));
                "conversations.replies"
            }
            None => "conversations.history",
        };
        let answer = self.call(method, Body::Form(form), READ_TIMEOUT).await?;
        Ok(items(&answer["messages"]).iter().map(|m| message(channel, m)).collect())
    }

    async fn update(&self, channel: &str, message_id: &str, body: Value) -> Result<()> {
        need("message id", message_id)?;
        let mut payload = body;
        if !payload.is_object() {
            return Err(Error::Invalid("a Slack message must be an object".into()));
        }
        payload["channel"] = json!(channel);
        payload["ts"] = json!(message_id);
        self.call("chat.update", Body::Json(payload), TIMEOUT).await.map(drop)
    }

    async fn delete(&self, channel: &str, message_id: &str) -> Result<()> {
        need("message id", message_id)?;
        let form = vec![("channel", channel.to_owned()), ("ts", message_id.to_owned())];
        self.call("chat.delete", Body::Form(form), TIMEOUT).await.map(drop)
    }
}
