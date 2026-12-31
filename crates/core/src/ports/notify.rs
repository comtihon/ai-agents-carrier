use async_trait::async_trait;

use crate::Object;

/// Where a step wants its messages, as the Slack fields of the step say.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ChatAddon {
    pub slack_notifications: bool,
    /// Overrides the deployment's approvals channel.
    pub slack_channel: Option<String>,
    /// A JSON template that replaces the built-in message.
    pub slack_payload: Option<String>,
}

impl ChatAddon {
    pub fn attached(&self) -> bool {
        let set = |field: &Option<String>| field.as_deref().is_some_and(|f| !f.is_empty());
        self.slack_notifications || set(&self.slack_channel) || set(&self.slack_payload)
    }
}

/// The suspension a message is about.
#[derive(Debug, Clone, Copy)]
pub struct Suspension<'a> {
    pub run_id: &'a str,
    pub step_id: &'a str,
    /// Tells the visits of a step apart, see [`carrier_graph::NodeContext::id`].
    pub visit: u32,
    /// The visit as the engine names it, never used again in the run.
    pub token: u64,
    /// The step runs again after a crash: what was sent is not sent again.
    pub replayed: bool,
    pub state: &'a Object,
}

impl<'a> Suspension<'a> {
    pub fn of(ctx: &'a carrier_graph::NodeContext) -> Self {
        Self {
            run_id: &ctx.run_id,
            step_id: &ctx.node,
            token: ctx.id,
            visit: u32::try_from(ctx.id).unwrap_or(u32::MAX),
            replayed: crate::step::is_replay(ctx),
            state: &ctx.state,
        }
    }
}

/// Key next to what a person is shown: why the message about it was not sent.
pub const NOT_SENT: &str = "notification_error";

/// Tells people that a run waits for them. Never fails a step: a message that
/// cannot be sent is logged, and the UI shows the question anyway.
///
/// Both methods return the state keys that remember the thread; the caller
/// merges them into the update it suspends with.
#[async_trait]
pub trait Notifier: Send + Sync {
    /// Post an agent's or an `ask_context` step's questions. A later round of
    /// the same run goes into the same thread.
    async fn questions(&self, at: Suspension<'_>, addon: &ChatAddon, questions: &[String]) -> Object;

    /// Post the open decisions of a dynamic step (its `dynamic_approval`
    /// interrupt payload), or of a `human_approval` one, with Approve / Reject
    /// buttons. Also returns [`NOT_SENT`], for the payload and not the state.
    async fn decisions(&self, at: Suspension<'_>, addon: &ChatAddon, payload: &Object) -> Object;
}
