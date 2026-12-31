//! Messages to people about a suspended step.

mod questions;
mod text;
mod webhook;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::{ChatAddon, KeyValueStore, Messaging, Notifier, SecretSource, Suspension, NOT_SENT};
use carrier_core::{Object, Value};
use carrier_net::HttpClient;

pub use questions::{button, request_id};
pub use text::{split_number, truncate, BLOCK_TEXT_LIMIT};
pub use webhook::NotifySpec;

use crate::effects::{EffectKey, Effects};
use crate::meta_llm::MetaLlm;

/// Secret with the Slack bot token.
const SLACK_BOT_TOKEN: &str = "SLACK_BOT_TOKEN";

#[derive(Debug, Clone, Default)]
pub struct NotifyConfig {
    /// Public address of this backend, for approve / reject links.
    pub base_url: String,
    /// Address of the web UI, for links to a run.
    pub ui_base_url: Option<String>,
    /// Chat channel for approvals and questions without one of their own.
    pub approvals_channel: Option<String>,
}

/// Sends notifications at most once per suspension, through chat or a
/// templated HTTP request.
pub struct SuspensionNotifier {
    http: HttpClient,
    chat: Option<Arc<dyn Messaging>>,
    secrets: Arc<dyn SecretSource>,
    effects: Effects,
    meta_llm: Option<MetaLlm>,
    config: NotifyConfig,
}

impl SuspensionNotifier {
    /// `chat`: `None` when no chat provider is configured; the UI still shows
    /// every question. `meta_llm` shortens texts too long for a chat message.
    pub fn new(
        http: HttpClient,
        chat: Option<Arc<dyn Messaging>>,
        secrets: Arc<dyn SecretSource>,
        state: Arc<dyn KeyValueStore>,
        meta_llm: Option<MetaLlm>,
        config: NotifyConfig,
    ) -> Self {
        Self { http, chat, secrets, effects: Effects::new(state), meta_llm, config }
    }

    /// Send the `notify` request of a `human_approval` step. Returns the state
    /// keys that let later notifications join the same Slack thread.
    pub async fn approval(&self, at: Suspension<'_>, spec: &NotifySpec) -> Object {
        self.quietly(at, "notify", async { webhook::send(self, at, spec).await }).await
    }

    /// Run `send` unless this suspension was already announced. A failure is
    /// logged, returned as [`NOT_SENT`] and never fails the step.
    async fn once<F>(&self, at: Suspension<'_>, label: &str, send: F) -> Object
    where
        F: std::future::Future<Output = carrier_core::Result<Object>>,
    {
        let key = EffectKey::at(at, label);
        let sent = self.effects.once(&key, async { send.await.map(Value::Object) }).await;
        match sent {
            Ok(Value::Object(update)) => update,
            Ok(_) => Object::new(),
            Err(error) => {
                tracing::warn!(run = at.run_id, step = at.step_id, %error, "cannot send a notification");
                failed(&error.to_string())
            }
        }
    }

    async fn quietly<F>(&self, at: Suspension<'_>, label: &str, send: F) -> Object
    where
        F: std::future::Future<Output = carrier_core::Result<Object>>,
    {
        let mut update = self.once(at, label, send).await;
        update.shift_remove(NOT_SENT);
        update
    }

    /// The state templates of a message see. The bot token is never in it.
    fn context(&self, at: Suspension<'_>) -> Object {
        let mut context = at.state.clone();
        context.shift_remove("slack_bot_token");
        context.insert("run_id".into(), at.run_id.into());
        let channel = self.config.approvals_channel.clone().unwrap_or_default();
        context.entry("slack_approvals_channel").or_insert(channel.into());
        context
    }

    fn run_link(&self, run_id: &str) -> Option<String> {
        let ui = self.config.ui_base_url.as_deref().filter(|url| !url.is_empty())?;
        Some(format!("{}/#run={run_id}", ui.trim_end_matches('/')))
    }
}

/// Not part of the run's state: only decisions show it, see [`NOT_SENT`].
fn failed(error: &str) -> Object {
    Object::from_iter([(NOT_SENT.to_owned(), error.into())])
}

#[async_trait]
impl Notifier for SuspensionNotifier {
    async fn questions(&self, at: Suspension<'_>, addon: &ChatAddon, questions: &[String]) -> Object {
        if questions.is_empty() {
            return Object::new();
        }
        self.quietly(at, "questions", async { questions::ask(self, at, addon, questions).await }).await
    }

    async fn decisions(&self, at: Suspension<'_>, addon: &ChatAddon, payload: &Object) -> Object {
        if !addon.attached() {
            return Object::new();
        }
        self.once(at, "decisions", async { questions::decide(self, at, addon, payload).await }).await
    }
}
