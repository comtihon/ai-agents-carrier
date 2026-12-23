//! The `github_trigger` and `github` step types.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::{EventTrigger, TRIGGER_PAYLOAD};
use carrier_steps::{EffectKey, Effects};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::merge::{self, Merge};
use super::policy::MergeMethod;
use super::pull_guard::{over, pull_state, PullState};
use super::settings::GitHub;
use crate::shared::json::{cut, string_list, text};
use crate::shared::steps::{flag, render, text_field, trigger_key, Recorder};

pub(super) const TRIGGER_TYPE: &str = "github_trigger";
const EVENT_KEY: &str = "github_event";
const TRIGGER: EventTrigger =
    EventTrigger::payload(TRIGGER_TYPE, "GitHub Trigger", Some("github"), EVENT_KEY, |step| {
        step.parse::<TriggerConfig>().map(drop)
    });
/// Longest wait for checks: a merge step must not hold a run for days.
const MAX_MERGE_WAIT: Duration = Duration::from_secs(7200);
/// Shortest time between two looks at the checks.
const MIN_POLL: Duration = Duration::from_secs(1);

/// `github_trigger`: publishes the event a routing rule started the run for.
///
/// The delivery may be minutes old, so the pull request is read again; if it
/// was closed or merged meanwhile the run is cancelled before any work.
pub struct GitHubTrigger {
    github: Arc<GitHub>,
}

impl GitHubTrigger {
    /// The step type.
    pub fn new(github: Arc<GitHub>) -> Self {
        Self { github }
    }
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct TriggerConfig {
    #[serde(default = "yes")]
    skip_if_pr_closed: bool,
}

struct GuardedTrigger {
    github: Arc<GitHub>,
    publish: Arc<dyn Node>,
}

impl StepType for GitHubTrigger {
    fn info(&self) -> StepTypeInfo {
        TRIGGER.info()
    }

    fn traits(&self) -> Traits {
        TRIGGER.traits()
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let publish = TRIGGER.build(step, ctx)?;
        if !step.parse::<TriggerConfig>()?.skip_if_pr_closed {
            return Ok(publish);
        }
        Ok(Arc::new(GuardedTrigger { github: Arc::clone(&self.github), publish }))
    }
}

#[async_trait]
impl Node for GuardedTrigger {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        if let Some(event) = ctx.state.get(TRIGGER_PAYLOAD) {
            if let Some(reason) = over(&self.github, event).await {
                return Err(NodeError::CancelRun(reason));
            }
        }
        self.publish.run(ctx).await
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    #[default]
    GetIssue,
    Comment,
    AddLabels,
    RemoveLabels,
    Merge,
    CheckPrOpen,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::GetIssue => "get_issue",
            Self::Comment => "comment",
            Self::AddLabels => "add_labels",
            Self::RemoveLabels => "remove_labels",
            Self::Merge => "merge",
            Self::CheckPrOpen => "check_pr_open",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubConfig {
    #[serde(default)]
    operation: Operation,
    #[serde(default, deserialize_with = "text_field")]
    repo: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    number: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    installation_id: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    text: Option<String>,
    #[serde(default)]
    labels: Value,
    #[serde(default, deserialize_with = "text_field")]
    wait_seconds: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    poll_seconds: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    merge_method: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
}

/// `github`: one operation on one issue or pull request.
pub struct GitHubStep {
    github: Arc<GitHub>,
    effects: Effects,
}

impl GitHubStep {
    /// The step type.
    pub fn new(github: Arc<GitHub>, effects: Effects) -> Self {
        Self { github, effects }
    }
}

struct GitHubNode {
    github: Arc<GitHub>,
    effects: Effects,
    config: GitHubConfig,
    /// Where the workflow's trigger publishes its event.
    event_key: String,
    recorder: Recorder,
}

impl StepType for GitHubStep {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "github", label: "GitHub", integration: Some("github"), trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, ..Traits::default() }
    }

    fn implicit_reads(&self, _: &Step, workflow: &WorkflowDefinition) -> Option<Vec<String>> {
        Some(vec![trigger_key(workflow, TRIGGER_TYPE, EVENT_KEY), TRIGGER_PAYLOAD.into()])
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: GitHubConfig = step.parse()?;
        let what = format!("github {}", config.operation.as_str());
        Ok(Arc::new(GitHubNode {
            github: Arc::clone(&self.github),
            effects: self.effects.clone(),
            event_key: trigger_key(ctx.workflow, TRIGGER_TYPE, EVENT_KEY),
            recorder: Recorder::new(step, what, config.ignore_errors),
            config,
        }))
    }
}

/// What a step acts on.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Subject {
    repo: String,
    number: String,
    installation: String,
}

enum Done {
    Result(Value),
    /// The pull request is over: end the run.
    Cancel(String),
    /// Look again after this time, with this scratch.
    Later(Duration, Value),
}

impl GitHubNode {
    fn subject(&self, state: &Object) -> Subject {
        let is_event = |key: &str| state.get(key).filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        let event = is_event(&self.event_key).or_else(|| is_event(TRIGGER_PAYLOAD)).unwrap_or(&Value::Null);
        let field = |template: &Option<String>, keys: &[&str]| match template {
            Some(template) => render(Some(template), state),
            None => keys.iter().map(|k| text(&event[*k]).trim().to_owned()).find(|t| !t.is_empty()).unwrap_or_default(),
        };
        Subject {
            repo: field(&self.config.repo, &["repo"]),
            number: field(&self.config.number, &["issue_number", "pr_number"]),
            installation: field(&self.config.installation_id, &["installation_id"]),
        }
    }

    async fn act(&self, ctx: &NodeContext, subject: &Subject) -> Result<Done> {
        if subject.repo.is_empty() || subject.number.is_empty() {
            return Err(Error::Invalid(
                "no repository or issue number: the run was not started by a GitHub routing rule (a run started by \
                 hand has no event); set repo and number on the step"
                    .into(),
            ));
        }
        let invalid = |_| Error::Invalid(format!("not an issue number: '{}'", cut(&subject.number, 40)));
        let number: u64 = subject.number.parse().map_err(invalid)?;
        let repo = Repo::parse(&subject.repo)?;
        let client = self.github.client_for(&subject.installation, repo.as_str()).await?;
        let state = &ctx.state;
        let result = match self.config.operation {
            Operation::GetIssue => client.issue(&repo, number).await?,
            Operation::Comment => {
                let body = render(self.config.text.as_ref(), state);
                if body.is_empty() {
                    return Err(Error::Invalid("comment needs a non-empty text".into()));
                }
                let comment = async { Ok(client.comment(&repo, number, &body).await?) };
                self.effects.once(&EffectKey::of(ctx, "comment"), comment).await?
            }
            Operation::AddLabels => client.add_labels(&repo, number, &self.labels(state)?).await?,
            Operation::RemoveLabels => {
                let mut removed = Vec::new();
                for label in self.labels(state)? {
                    // One that is not there is fine: the goal is "not there".
                    if client.remove_label(&repo, number, &label).await? {
                        removed.push(label);
                    }
                }
                json!({"removed": removed})
            }
            Operation::Merge => {
                let waiting = self.merge_wait(ctx, subject, number)?;
                return self.merge(state, &client, &repo, &waiting).await;
            }
            // Fails open: a GitHub blip must not stop work.
            Operation::CheckPrOpen => match pull_state(&client, &repo, number).await {
                Ok(PullState::Over(reason)) => return Ok(Done::Cancel(reason)),
                Ok(PullState::Open(state)) => json!({"state": state, "merged": false}),
                Err(error) => {
                    tracing::warn!(run = ctx.run_id, step = ctx.node, %error, "could not check the pull request");
                    json!({"state": "unknown", "merged": false, "checked": false})
                }
            },
        };
        Ok(Done::Result(result))
    }

    fn labels(&self, state: &Object) -> Result<Vec<String>> {
        let labels = string_list(&carrier_expr::render_value(&self.config.labels, state));
        if labels.is_empty() {
            return Err(Error::Invalid(format!("{} needs at least one label", self.config.operation.as_str())));
        }
        Ok(labels)
    }

    fn seconds(&self, name: &str, template: Option<&String>, state: &Object, default: f64) -> Result<Duration> {
        let raw = render(template, state);
        let seconds = if raw.is_empty() { Some(default) } else { raw.parse().ok().filter(|s: &f64| s.is_finite()) };
        let seconds = seconds.ok_or_else(|| Error::Invalid(format!("{name} is not a number: '{}'", cut(&raw, 40))))?;
        Ok(Duration::from_secs_f64(seconds.clamp(0.0, MAX_MERGE_WAIT.as_secs_f64())))
    }

    /// Merge once the head commit is green. While checks are pending the step
    /// asks to be run again, holding no task.
    async fn merge(&self, state: &Object, client: &Installation, repo: &Repo, waiting: &MergeWait) -> Result<Done> {
        let method = match render(self.config.merge_method.as_ref(), state).as_str() {
            "" => None,
            "merge" => Some(MergeMethod::Merge),
            "squash" => Some(MergeMethod::Squash),
            "rebase" => Some(MergeMethod::Rebase),
            other => {
                return Err(Error::Invalid(format!(
                    "merge_method must be merge, squash or rebase, not '{}'",
                    cut(other, 40)
                )))
            }
        };
        let every = self.seconds("poll_seconds", self.config.poll_seconds.as_ref(), state, 30.0)?;
        let policy = self.github.policy().await?.auto_merge;
        let number = waiting.number;
        let why = match merge::poll(client, repo, number, &policy, method).await? {
            Merge::Merged { sha, already } => {
                let mut result = json!({
                    "action": "merge", "repo": repo.as_str(), "pr_number": number, "merged": true, "sha": sha,
                });
                result[if already { "already_merged" } else { "reason" }] =
                    if already { json!(true) } else { Value::Null };
                return Ok(Done::Result(result));
            }
            Merge::Refused(why) => return Err(Error::Conflict(format!("not merged: {why}"))),
            Merge::Pending(why) => why,
        };
        let left = (waiting.until - Utc::now()).to_std().unwrap_or_default();
        if left.is_zero() {
            let waited = waiting.seconds;
            return Err(Error::Conflict(format!("not merged: checks not green after {waited} s: {why}")));
        }
        Ok(Done::Later(every.min(left).max(MIN_POLL), json!(waiting)))
    }

    /// The wait the step is in, or a new one that begins now.
    fn merge_wait(&self, ctx: &NodeContext, subject: &Subject, number: u64) -> Result<MergeWait> {
        if let Some(waiting) = MergeWait::of(ctx) {
            return Ok(waiting);
        }
        let wait = self.seconds("wait_seconds", self.config.wait_seconds.as_ref(), &ctx.state, 1800.0)?;
        Ok(MergeWait { until: Utc::now() + wait, seconds: wait.as_secs(), subject: subject.clone(), number })
    }
}

/// Scratch of a merge step between two looks. The pull request is part of it:
/// a parallel step that changes the state must not redirect the merge.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MergeWait {
    until: DateTime<Utc>,
    /// The whole wait, for the message.
    seconds: u64,
    subject: Subject,
    number: u64,
}

impl MergeWait {
    fn of(ctx: &NodeContext) -> Option<Self> {
        Self::deserialize(ctx.scratch.as_ref()?).ok()
    }
}

#[async_trait]
impl Node for GitHubNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let closed = ctx.state.get("_pr_closed_cancel").is_some_and(carrier_expr::truthy);
        if closed && self.config.operation == Operation::Comment {
            // The pull request is gone; labels are still cleaned up.
            return Ok(NodeOutcome::Skipped);
        }
        let subject = MergeWait::of(&ctx).map_or_else(|| self.subject(&ctx.state), |waiting| waiting.subject);
        let result = match self.act(&ctx, &subject).await {
            Ok(Done::Cancel(reason)) => return Err(NodeError::CancelRun(reason)),
            Ok(Done::Later(after, scratch)) => return Ok(NodeOutcome::again(after, scratch)),
            Ok(Done::Result(result)) => Ok(result),
            Err(error) => Err(error),
        };
        let facts = Object::from_iter([
            ("operation".to_owned(), json!(self.config.operation.as_str())),
            ("repo".to_owned(), json!(subject.repo)),
            ("number".to_owned(), json!(subject.number.parse::<u64>().ok())),
        ]);
        self.recorder.record(&ctx, facts, result)
    }
}

#[cfg(test)]
#[path = "steps_tests.rs"]
mod tests;
