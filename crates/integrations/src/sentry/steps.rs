//! The `sentry_trigger` and `sentry` step types.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::{EventTrigger, TRIGGER_PAYLOAD};
use carrier_steps::{EffectKey, Effects};
use serde::Deserialize;

use super::client::IssueStatus;
use super::settings::Sentry;
use super::trigger::Filter;
use crate::shared::json::{cut, text};
use crate::shared::steps::{flag, render, text_field, trigger_key, Recorder};

pub(super) const TRIGGER_TYPE: &str = "sentry_trigger";
const EVENT_KEY: &str = "sentry_issue";

/// `sentry_trigger`: publishes the issue whose webhook started the run.
pub const SENTRY_TRIGGER: EventTrigger =
    EventTrigger::payload(TRIGGER_TYPE, "Sentry Trigger", Some("sentry"), EVENT_KEY, |step| {
        step.parse::<Filter>().map(drop)
    });

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    #[default]
    GetIssue,
    GetLatestEvent,
    UpdateStatus,
    Assign,
    Comment,
    LinkPr,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::GetIssue => "get_issue",
            Self::GetLatestEvent => "get_latest_event",
            Self::UpdateStatus => "update_status",
            Self::Assign => "assign",
            Self::Comment => "comment",
            Self::LinkPr => "link_pr",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Config {
    #[serde(default)]
    operation: Operation,
    #[serde(default, deserialize_with = "text_field")]
    issue_id: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    status: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    assignee: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    text: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    pr_url: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
}

/// `sentry`: one operation on one issue.
pub struct SentryStep {
    sentry: Arc<Sentry>,
    effects: Effects,
}

impl SentryStep {
    /// The step type.
    pub fn new(sentry: Arc<Sentry>, effects: Effects) -> Self {
        Self { sentry, effects }
    }
}

struct SentryNode {
    sentry: Arc<Sentry>,
    effects: Effects,
    config: Config,
    /// Where the workflow's trigger publishes its issue.
    event_key: String,
    recorder: Recorder,
}

impl StepType for SentryStep {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "sentry", label: "Sentry", integration: Some("sentry"), trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, ..Traits::default() }
    }

    fn implicit_reads(&self, step: &Step, workflow: &WorkflowDefinition) -> Option<Vec<String>> {
        let explicit = step.parse::<Config>().is_ok_and(|c| c.issue_id.is_some());
        let event = || vec![trigger_key(workflow, TRIGGER_TYPE, EVENT_KEY), TRIGGER_PAYLOAD.into()];
        Some(if explicit { Vec::new() } else { event() })
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        let what = format!("sentry {}", config.operation.as_str());
        Ok(Arc::new(SentryNode {
            sentry: Arc::clone(&self.sentry),
            effects: self.effects.clone(),
            event_key: trigger_key(ctx.workflow, TRIGGER_TYPE, EVENT_KEY),
            recorder: Recorder::new(step, what, config.ignore_errors),
            config,
        }))
    }
}

impl SentryNode {
    fn issue(&self, state: &Object) -> String {
        if self.config.issue_id.is_some() {
            return render(self.config.issue_id.as_ref(), state);
        }
        // A run restarted before its trigger step has only the payload.
        let events = [self.event_key.as_str(), TRIGGER_PAYLOAD].into_iter().filter_map(|key| state.get(key));
        events.map(|e| text(&e["issue_id"]).trim().to_owned()).find(|id| !id.is_empty()).unwrap_or_default()
    }

    async fn act(&self, ctx: &NodeContext, issue: &str) -> Result<Value> {
        let state = &*ctx.state;
        let client = self.sentry.client().await?;
        if issue.is_empty() {
            return Err(Error::Invalid(
                "no Sentry issue id. The run was not started by a Sentry webhook (a run started by hand has no \
                 issue); set issue_id on the step or start the run from Sentry"
                    .into(),
            ));
        }
        let config = &self.config;
        let status = render(config.status.as_ref(), state);
        match config.operation {
            Operation::GetIssue => client.issue(issue).await,
            Operation::GetLatestEvent => client.latest_event(issue).await,
            Operation::UpdateStatus => client.set_status(issue, IssueStatus::parse(&status)?).await,
            Operation::Assign => client.assign(issue, &render(config.assignee.as_ref(), state)).await,
            Operation::Comment => {
                let text = render(config.text.as_ref(), state);
                self.effects.once(&EffectKey::of(ctx, "comment"), client.comment(issue, &text)).await
            }
            Operation::LinkPr => {
                let url = render(config.pr_url.as_ref(), state);
                if !url.starts_with("https://") && !url.starts_with("http://") {
                    return Err(Error::Invalid(format!("link_pr needs an http(s) pr_url, got '{}'", cut(&url, 80))));
                }
                // Checked before the comment: a typo must not leave half the work done.
                let status = Some(status).filter(|s| !s.is_empty()).map(|s| IssueStatus::parse(&s)).transpose()?;
                let text = render(config.text.as_ref(), state);
                let text = if text.is_empty() { format!("Fix proposed in {url}") } else { format!("{text}\n\n{url}") };
                let comment = self.effects.once(&EffectKey::of(ctx, "comment"), client.comment(issue, &text)).await?;
                let mut result = json!({"comment": comment});
                if let Some(status) = status {
                    result["issue"] = client.set_status(issue, status).await?;
                }
                Ok(result)
            }
        }
    }
}

#[async_trait]
impl Node for SentryNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let issue = self.issue(&ctx.state);
        let result = self.act(&ctx, &issue).await;
        let facts = [("operation", self.config.operation.as_str()), ("issue_id", &issue)];
        let facts = facts.into_iter().map(|(name, value)| (name.to_owned(), json!(value))).collect();
        self.recorder.record(&ctx, facts, result)
    }
}
