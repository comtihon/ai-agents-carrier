//! Sentry: settings, webhooks that start runs, and steps that act on issues.

mod client;
mod settings;
mod steps;
mod trigger;

pub use client::{IssueStatus, SentryClient};
pub use settings::{Sentry, SentryDeployment, SentryDeps, SentrySettingsRequest, SentryView};
pub use steps::{SentryStep, SENTRY_TRIGGER};
pub use trigger::{Dispatched, SentryDispatcher};

/// Namespace of the "this issue started a run already" claims.
const NAMESPACE: &str = "sentry_trigger_dedup";

#[cfg(test)]
mod tests;
