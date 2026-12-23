//! Slack: the [`carrier_core::ports::Messaging`] provider, and reading what Slack sends back.

mod inbound;
mod provider;

pub use inbound::{parse_answers, Click, ClickAction, SlackEvent, SlackInbound};
pub use provider::Slack;

#[cfg(test)]
mod tests;
