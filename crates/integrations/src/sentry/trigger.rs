//! Which Sentry webhooks start which workflows.
//!
//! Sentry sends every webhook of an integration to one URL. Each delivery is
//! offered to every workflow with a `sentry_trigger` step; one issue starts at
//! most one run per trigger within the trigger's deduplication window.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::{KeyValueStore, Repository, RunStarter, StartRun};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::triggers::{TRIGGER_INFO, TRIGGER_PAYLOAD};
use serde::{Deserialize, Serialize};

use super::steps::TRIGGER_TYPE;
use super::NAMESPACE;
use crate::shared::claims::Claims;
use crate::shared::json::{first_text, string_list, text};

/// The issue a delivery is about, as steps see it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(super) struct Issue {
    pub resource: &'static str,
    pub action: String,
    pub issue_id: String,
    pub short_id: String,
    pub title: String,
    pub culprit: String,
    pub level: String,
    pub status: String,
    pub platform: String,
    pub project: String,
    pub project_id: String,
    pub permalink: String,
    pub count: String,
    pub user_count: Value,
    pub first_seen: String,
    pub last_seen: String,
    pub environment: String,
    pub event_id: String,
    pub triggered_rule: String,
}

impl Issue {
    /// `None` when the delivery is not about an issue (comment, metric alert, …).
    pub fn read(resource: &str, payload: &Value) -> Option<Self> {
        let data = &payload["data"];
        let action = text(&payload["action"]);
        let issue = match resource {
            "issue" => {
                let issue = &data["issue"];
                let field = |name: &str| text(&issue[name]);
                Self {
                    resource: "issue",
                    action,
                    issue_id: field("id"),
                    short_id: field("shortId"),
                    title: field("title"),
                    culprit: field("culprit"),
                    level: field("level"),
                    status: field("status"),
                    platform: field("platform"),
                    project: text(&issue["project"]["slug"]),
                    project_id: text(&issue["project"]["id"]),
                    permalink: first_text([&issue["permalink"], &issue["web_url"]]),
                    count: field("count"),
                    user_count: issue["userCount"].clone(),
                    first_seen: field("firstSeen"),
                    last_seen: field("lastSeen"),
                    ..Self::default()
                }
            }
            "event_alert" => {
                let event = &data["event"];
                let field = |name: &str| text(&event[name]);
                Self {
                    resource: "event_alert",
                    action,
                    issue_id: first_text([&event["issue_id"], &event["group_id"]]),
                    title: field("title"),
                    culprit: field("culprit"),
                    level: field("level"),
                    platform: field("platform"),
                    // Alerts carry the project's number, rarely its slug.
                    project: first_text([&event["project_slug"], &event["project"]]),
                    project_id: field("project"),
                    permalink: first_text([&event["issue_url"], &event["web_url"]]),
                    environment: field("environment"),
                    event_id: field("event_id"),
                    triggered_rule: text(&data["triggered_rule"]),
                    ..Self::default()
                }
            }
            _ => return None,
        };
        (!issue.issue_id.is_empty()).then_some(issue)
    }

    fn request_text(&self) -> String {
        let id = if self.short_id.is_empty() { &self.issue_id } else { &self.short_id };
        format!("Sentry {} {id}: {}", self.action, self.title).trim().to_owned()
    }
}

/// The fields of a `sentry_trigger` step.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Filter {
    actions: Value,
    projects: Value,
    levels: Value,
    dedup_window_seconds: Value,
}

/// Sentry renamed "ignored" to "archived"; either spelling means both.
fn canonical(action: &str) -> &str {
    if action == "archived" {
        "ignored"
    } else {
        action
    }
}

impl Filter {
    pub fn matches(&self, issue: &Issue) -> bool {
        let actions = string_list(&self.actions);
        let action = canonical(&issue.action);
        let wanted = match actions.is_empty() {
            true => action == "created",
            false => actions.iter().any(|a| canonical(a) == action),
        };
        let among = |list: &Value, values: &[&str]| {
            let list = string_list(list);
            list.is_empty() || list.iter().any(|item| values.iter().any(|v| v.eq_ignore_ascii_case(item)))
        };
        wanted && among(&self.projects, &[&issue.project, &issue.project_id]) && among(&self.levels, &[&issue.level])
    }

    fn window(&self, default: Duration) -> Duration {
        let seconds = text(&self.dedup_window_seconds).trim().parse::<i64>();
        seconds.map_or(default, |s| Duration::from_secs(u64::try_from(s).unwrap_or_default()))
    }
}

/// What became of a delivery, counted over the workflows with a trigger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Dispatched {
    /// Runs started.
    pub runs: u32,
    /// Workflows the issue has started a run of already.
    pub duplicates: u32,
    /// Workflows no trigger of which matches.
    pub unmatched: u32,
}

/// Starts runs for Sentry deliveries.
pub struct SentryDispatcher {
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
    starter: Arc<dyn RunStarter>,
    claims: Claims,
    window: Duration,
}

impl SentryDispatcher {
    /// `window` is `SENTRY_DEDUP_WINDOW_SECONDS`, for triggers without one.
    pub fn new(
        workflows: Arc<dyn Repository<WorkflowDefinition>>,
        starter: Arc<dyn RunStarter>,
        claims: Arc<dyn KeyValueStore>,
        window: Duration,
    ) -> Self {
        Self { workflows, starter, claims: Claims::new(claims, NAMESPACE), window }
    }

    /// Handle a delivery whose signature was checked. `resource` is the
    /// `Sentry-Hook-Resource` header, `request_id` the `Request-ID` one.
    pub async fn dispatch(&self, resource: &str, payload: &Value, request_id: Option<&str>) -> Result<Dispatched> {
        let mut counts = Dispatched::default();
        let Some(issue) = Issue::read(resource.trim(), payload) else { return Ok(counts) };
        for workflow in self.workflows.list().await?.into_iter().filter(|w| w.enabled) {
            let triggers: Vec<_> = workflow.steps.iter().filter(|s| s.kind == TRIGGER_TYPE).collect();
            if triggers.is_empty() {
                continue;
            }
            // The first trigger that matches wins: one run per workflow.
            let matching = triggers.into_iter().find_map(|step| {
                let filter: Filter = step.parse().ok()?;
                filter.matches(&issue).then_some((step, filter))
            });
            let Some((step, filter)) = matching else {
                counts.unmatched += 1;
                continue;
            };
            let window = filter.window(self.window);
            let claim = format!("{}:{}:{}", workflow.id, step.id, issue.issue_id);
            if !window.is_zero() && !self.claims.claim(&claim, window).await? {
                counts.duplicates += 1;
                continue;
            }
            match self.start(&workflow.id, step, &issue, request_id).await {
                Ok(run) => {
                    tracing::info!(run, workflow = workflow.id, issue = issue.issue_id, "Sentry started a run");
                    counts.runs += 1;
                }
                Err(error) => {
                    if !matches!(error, Error::Conflict(_)) {
                        tracing::error!(workflow = workflow.id, %error, "starting a run for Sentry failed");
                    }
                    // The next delivery may try again.
                    if !window.is_zero() {
                        self.claims.release(&claim).await?;
                    }
                }
            }
        }
        Ok(counts)
    }

    async fn start(&self, workflow: &str, step: &Step, issue: &Issue, request_id: Option<&str>) -> Result<String> {
        let request_id = request_id.map(str::trim).filter(|id| !id.is_empty());
        let info = json!({
            "source": "sentry",
            "resource": issue.resource,
            "action": issue.action,
            "request_id": request_id,
            "step_id": step.id,
        });
        let state = [(TRIGGER_PAYLOAD.to_owned(), json!(issue)), (TRIGGER_INFO.to_owned(), info)];
        let request = StartRun {
            workflow_id: workflow.to_owned(),
            user_request: issue.request_text(),
            state: Object::from_iter(state),
            // Sentry repeats a delivery with the same id.
            trigger_message_id: request_id.map(|id| format!("sentry/{id}")),
            ..StartRun::default()
        };
        self.starter.start(request).await
    }
}
