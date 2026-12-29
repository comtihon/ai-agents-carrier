use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::Messaging;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext};
use serde::Deserialize;

use crate::effects::{EffectKey, Effects};
use crate::outcome::{Outcome, Output};
use crate::{fields, template};

/// Messages read when the step sets no `limit`; Slack's own default.
const DEFAULT_LIMIT: u32 = 100;
/// Enough for any thread a step reads back.
const THREAD_LIMIT: u32 = 1000;

/// `slack`: post to or read from any registered chat provider.
pub struct Chat {
    providers: Vec<Arc<dyn Messaging>>,
    effects: Effects,
}

impl Chat {
    pub fn new(providers: Vec<Arc<dyn Messaging>>, effects: Effects) -> Self {
        Self { providers, effects }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    #[default]
    Post,
    Reply,
    History,
    Thread,
    Dm,
    Delete,
}

#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default, deserialize_with = "fields::keyword")]
    action: Action,
    #[serde(default, deserialize_with = "fields::text")]
    provider: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    channel: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    text: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    thread_id: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    user_id: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    message_id: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    oldest: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    limit: Option<String>,
    /// A state path to a list of `{thread_id, text}`, or the list itself.
    #[serde(default)]
    items: Value,
    #[serde(default, deserialize_with = "fields::flag")]
    skip_if_replied: bool,
    #[serde(default, deserialize_with = "fields::flag")]
    unfurl: bool,
    #[serde(default, deserialize_with = "fields::flag")]
    ignore_errors: bool,
}

#[async_trait]
impl StepType for Chat {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "slack", label: "Slack", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        let name = config.provider.as_deref().unwrap_or("slack");
        let provider = self.providers.iter().find(|p| p.name() == name).cloned();
        Ok(Arc::new(ChatNode { output: Output::of(step), config, provider, effects: self.effects.clone() }))
    }
}

struct ChatNode {
    output: Output,
    config: Config,
    /// `None`: not registered, reported when the step runs.
    provider: Option<Arc<dyn Messaging>>,
    effects: Effects,
}

#[async_trait]
impl Node for ChatNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match self.act(&ctx).await {
            Ok(result) => self.output.done(result),
            Err(error) if self.config.ignore_errors => {
                let value = match self.config.action {
                    // Still a list, so a script reading it iterates.
                    Action::History | Action::Thread => json!([]),
                    _ => json!({ "error": error.to_string() }),
                };
                self.output.soft_failed(&ctx, error, value)
            }
            Err(error) => self.output.failed(&ctx, error),
        }
    }
}

impl ChatNode {
    async fn act(&self, ctx: &NodeContext) -> Result<Value> {
        let provider = self.provider.as_deref().ok_or_else(|| {
            let name = self.config.provider.as_deref().unwrap_or("slack");
            Error::Invalid(format!("Unknown messaging provider '{name}', or it is not configured"))
        })?;
        let state = &ctx.state;
        let config = &self.config;
        let channel = || self.need("channel", &config.channel, state);
        match config.action {
            Action::Post => {
                let channel = channel()?;
                let post = self.post(provider, &channel, None, self.text(state));
                self.effects.once(&EffectKey::of(ctx, "post"), post).await
            }
            Action::Reply => self.reply(provider, &channel()?, ctx).await,
            Action::History => {
                let oldest = template::word(config.oldest.as_deref(), state);
                let limit = template::word(config.limit.as_deref(), state).and_then(|l| l.parse().ok());
                let limit = limit.filter(|l| *l > 0).unwrap_or(DEFAULT_LIMIT);
                provider.history(&channel()?, None, oldest.as_deref(), limit).await.map(Value::Array)
            }
            Action::Thread => {
                let (channel, thread) = (channel()?, self.need("thread_id", &config.thread_id, state)?);
                provider.history(&channel, Some(&thread), None, THREAD_LIMIT).await.map(Value::Array)
            }
            Action::Dm => {
                let user = self.need("user_id", &config.user_id, state)?;
                let send = async {
                    let channel = provider.open_dm(&user).await?;
                    let mut posted = self.post(provider, &channel, None, self.text(state)).await?;
                    posted["user_id"] = user.as_str().into();
                    Ok(posted)
                };
                self.effects.once(&EffectKey::of(ctx, "dm"), send).await
            }
            Action::Delete => {
                let (channel, message) = (channel()?, self.need("message_id", &config.message_id, state)?);
                provider.delete(&channel, &message).await?;
                Ok(json!({ "deleted": true, "message_id": message, "channel": channel }))
            }
        }
    }

    fn text(&self, state: &Object) -> String {
        self.config.text.as_deref().map(|t| template::text(t, state)).unwrap_or_default()
    }

    fn need(&self, field: &str, value: &Option<String>, state: &Object) -> Result<String> {
        template::word(value.as_deref(), state)
            .ok_or_else(|| Error::Invalid(format!("step '{}' needs a non-empty '{field}'", self.output.step)))
    }

    async fn post(&self, provider: &dyn Messaging, channel: &str, thread: Option<&str>, text: String) -> Result<Value> {
        let mut body = json!({ "text": text });
        if self.config.unfurl {
            // Providers keep previews off unless asked.
            body["unfurl_links"] = true.into();
            body["unfurl_media"] = true.into();
        }
        let message_id = provider.post(channel, thread, body).await?;
        Ok(json!({ "message_id": message_id, "channel": channel }))
    }

    async fn reply(&self, provider: &dyn Messaging, channel: &str, ctx: &NodeContext) -> Result<Value> {
        let state = &ctx.state;
        let Some(items) = self.batch(state)? else {
            let thread = self.need("thread_id", &self.config.thread_id, state)?;
            return self.reply_once(provider, channel, &thread, &self.text(state), &EffectKey::of(ctx, "reply")).await;
        };
        let (mut posted, mut skipped) = (Vec::new(), Vec::new());
        for (index, item) in items.iter().enumerate().filter(|(_, item)| item.is_object()) {
            let key = EffectKey::of(ctx, &format!("reply:{index}"));
            // `thread_ts` is Slack's own name for it.
            let thread = [&item["thread_id"], &item["thread_ts"]].into_iter().find(|t| carrier_expr::truthy(t));
            let thread = thread.map(as_text).unwrap_or_default();
            let result = self.reply_once(provider, channel, &thread, &as_text(&item["text"]), &key).await?;
            if result["skipped"] == true {
                skipped.push(json!({ "thread_id": thread, "reason": result["reason"] }));
            } else {
                posted.push(result);
            }
        }
        let (posted_count, skipped_count) = (posted.len(), skipped.len());
        Ok(json!({
            "posted": posted, "skipped": skipped, "posted_count": posted_count, "skipped_count": skipped_count,
        }))
    }

    /// The list `items` names; `None` when the step describes a single reply.
    fn batch(&self, state: &Object) -> Result<Option<Vec<Value>>> {
        let items = match &self.config.items {
            Value::String(path) if !path.trim().is_empty() => carrier_expr::lookup(state, path.trim()).cloned(),
            list @ Value::Array(_) => Some(template::deep(list, state)),
            _ => None,
        };
        match items {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(items)) => Ok(Some(items)),
            Some(_) => Err(Error::Invalid(format!(
                "step '{}' items path '{}' is not a list",
                self.output.step,
                as_text(&self.config.items)
            ))),
        }
    }

    async fn reply_once(
        &self,
        provider: &dyn Messaging,
        channel: &str,
        thread: &str,
        text: &str,
        key: &EffectKey,
    ) -> Result<Value> {
        let skipped = |reason: &str| json!({ "skipped": true, "reason": reason, "thread_id": thread });
        if thread.is_empty() || text.is_empty() {
            return Ok(skipped("incomplete"));
        }
        if self.config.skip_if_replied {
            let replies = provider.history(channel, Some(thread), None, THREAD_LIMIT).await?;
            // The thread includes its root message, which is not a reply.
            if replies.iter().any(|m| m["text"] == text && m["id"] != thread) {
                return Ok(skipped("already_replied"));
            }
        }
        let send = async {
            let mut sent = self.post(provider, channel, Some(thread), text.to_owned()).await?;
            sent["thread_id"] = thread.into();
            Ok(sent)
        };
        self.effects.once(key, send).await
    }
}

fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
