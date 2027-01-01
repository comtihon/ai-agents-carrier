//! The `github_trigger` and `github` step types.

mod approve;
mod base;
mod change;
mod forward;
mod moved;
mod options;
mod read;
mod review;
mod trigger;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{WorkflowDefinition, WorkflowRef};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::TRIGGER_PAYLOAD;
use carrier_steps::{EffectKey, Effects};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::api::{Installation, Repo};
use super::apps::Needs;
use super::forks::ForksNode;
use super::limits::{Place, Use};
use super::merge::{self, Merge};
use super::policy::MergeMethod;
use super::pull_guard::{state_of, PullState};
use super::router::Router;
use super::settings::GitHub;
use super::{readiness, reviews, sync};
use crate::shared::json::{cut, string_list, text};
use crate::shared::steps::{flag, render, text_field, trigger_key, Recorder};
use options::Options;
pub use trigger::GitHubTrigger;
pub(super) use trigger::TRIGGER_TYPE;

/// Where the trigger puts the event, which the step works on by default.
const EVENT_KEY: &str = "github_event";
/// Longest wait of one step: it must not hold a run for days.
const MAX_WAIT: Duration = Duration::from_secs(7200);
/// GitHub takes 65536 characters.
const MAX_COMMENT: usize = 65_000;
/// Shortest time between two looks at a pull request.
const MIN_POLL: Duration = Duration::from_secs(1);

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
    SyncBranch,
    CheckMergeable,
    CheckChange,
    CommitChange,
    CheckBase,
    RetryChecks,
    FixBase,
    SubmitReview,
    DismissReviews,
    /// See [`ForksNode`]: about no single pull request.
    SyncForks,
    ForwardBase,
    Approve,
    CheckMoved,
    ReadChange,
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
            Self::SyncBranch => "sync_branch",
            Self::CheckMergeable => "check_mergeable",
            Self::CheckChange => "check_change",
            Self::CommitChange => "commit_change",
            Self::CheckBase => "check_base",
            Self::RetryChecks => "retry_checks",
            Self::FixBase => "fix_base",
            Self::SubmitReview => "submit_review",
            Self::DismissReviews => "dismiss_reviews",
            Self::SyncForks => "sync_forks",
            Self::ForwardBase => "forward_base",
            Self::Approve => "approve",
            Self::CheckMoved => "check_moved",
            Self::ReadChange => "read_change",
        }
    }

    /// Seconds to wait altogether and between two looks, unless the step says.
    fn pace(self) -> (f64, f64) {
        match self {
            Self::SyncBranch => (600.0, 10.0),
            Self::CheckMergeable | Self::CheckMoved | Self::ReadChange => (300.0, 15.0),
            Self::CheckChange | Self::CommitChange | Self::FixBase => (300.0, 10.0),
            Self::CheckBase => (3600.0, 30.0),
            Self::RetryChecks => (MAX_WAIT.as_secs_f64(), 60.0),
            _ => (1800.0, 30.0),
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
    /// `None` = any head will do; a template that finds nothing is not that.
    #[serde(default, deserialize_with = "text_field")]
    expected_head_sha: Option<String>,
    /// The same for the base branch.
    #[serde(default, deserialize_with = "text_field")]
    expected_base_branch: Option<String>,
    /// Of `check_moved`: the commit of the base branch the work began with.
    #[serde(default, deserialize_with = "text_field")]
    since: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    wait_for_checks: bool,
    /// Of `read_change`: the characters of each text it makes.
    #[serde(default, deserialize_with = "text_field")]
    max_chars: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
    /// See [`Options`].
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    fallback_app: Option<String>,
    #[serde(default)]
    change: Value,
    #[serde(default)]
    checked: Value,
    /// Of `commit_change`: the `human_approval` step whose yes counts instead
    /// of the rules, for the change it was about.
    #[serde(default)]
    approved_by: Option<String>,
    #[serde(default)]
    paths: Value,
    #[serde(default)]
    allow: Option<BTreeSet<sync::Kind>>,
    /// Of `fix_base`: what an agent found out about the problem.
    #[serde(default, deserialize_with = "text_field")]
    diagnosis: Option<String>,
    /// Of `submit_review`.
    #[serde(default)]
    verdict: Option<reviews::Verdict>,
    /// Of a comment that holds an approval back: the text to approve with when
    /// the checks are green.
    #[serde(default, deserialize_with = "text_field")]
    approve_when_ready: Option<String>,
    /// Of a comment: the review found nothing to change, so what carrier asked
    /// for before no longer blocks.
    #[serde(default, deserialize_with = "flag")]
    passed: bool,
    /// Of `dismiss_reviews`: also those for the current head.
    #[serde(default, deserialize_with = "flag")]
    all: bool,
}

/// `github`: one operation on one issue or pull request, or `sync_forks`.
pub struct GitHubStep {
    github: Arc<GitHub>,
    effects: Effects,
    router: Option<Arc<Router>>,
}

impl GitHubStep {
    /// The step type.
    pub fn new(github: Arc<GitHub>, effects: Effects) -> Self {
        Self { github, effects, router: None }
    }

    /// With `router`, which `sync_forks` starts its runs with.
    #[must_use]
    pub fn starting_runs(self, router: Arc<Router>) -> Self {
        Self { router: Some(router), ..self }
    }
}

struct GitHubNode {
    github: Arc<GitHub>,
    effects: Effects,
    config: GitHubConfig,
    options: Options,
    /// For the limits of the Apps it names.
    workflow: WorkflowRef,
    /// Where the workflow's trigger publishes its event.
    event_key: String,
    recorder: Recorder,
    max_loops: Option<u32>,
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
        if config.operation == Operation::SyncForks {
            return Ok(Arc::new(ForksNode::new(step, ctx.workflow, self.router.clone())?));
        }
        if config.operation == Operation::FixBase {
            base::check_workflow(step, ctx.workflow)?;
        }
        let what = format!("github {}", config.operation.as_str());
        Ok(Arc::new(GitHubNode {
            github: Arc::clone(&self.github),
            effects: self.effects.clone(),
            event_key: trigger_key(ctx.workflow, TRIGGER_TYPE, EVENT_KEY),
            options: Options::of(&config)?,
            workflow: ctx.workflow.into(),
            recorder: Recorder::new(step, what, config.ignore_errors),
            max_loops: step.max_loops,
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
    fn event<'a>(&self, state: &'a Object) -> &'a Value {
        let is_event = |key: &str| state.get(key).filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        is_event(&self.event_key).or_else(|| is_event(TRIGGER_PAYLOAD)).unwrap_or(&Value::Null)
    }

    fn subject(&self, state: &Object) -> Subject {
        let event = self.event(state);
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
        if self.config.operation == Operation::FixBase && !subject.repo.is_empty() && subject.number.is_empty() {
            return self.fix_branch(ctx, subject).await;
        }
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
                // Agents write long texts, and GitHub refuses more.
                let body = cut(&render(self.config.text.as_ref(), state), MAX_COMMENT);
                if body.is_empty() {
                    return Err(Error::Invalid("comment needs a non-empty text".into()));
                }
                let client = self.writer(&client, &repo, number).await?;
                let comment = async {
                    let mut posted = client.comment(&repo, number, &body).await?;
                    if let Some(posted) = posted.as_object_mut() {
                        posted.insert("text".into(), body.clone().into());
                    }
                    Ok(posted)
                };
                self.effects.once(&EffectKey::of(ctx, "comment"), comment).await?
            }
            Operation::AddLabels => {
                let labels = self.labels(state)?;
                self.writer(&client, &repo, number).await?.add_labels(&repo, number, &labels).await?
            }
            Operation::RemoveLabels => {
                let client = self.writer(&client, &repo, number).await?;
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
                let waiting = self.waiting(ctx, subject, number)?;
                return self.merge(state, &client, &repo, waiting).await;
            }
            Operation::SyncBranch => {
                let waiting = self.waiting(ctx, subject, number)?;
                return self.sync(ctx, &client, &repo, waiting).await;
            }
            Operation::CheckMergeable => {
                let waiting = self.waiting(ctx, subject, number)?;
                return self.check_mergeable(state, &client, &repo, waiting).await;
            }
            Operation::CheckMoved => {
                let waiting = self.waiting(ctx, subject, number)?;
                return self.check_moved(ctx, &client, &repo, waiting).await;
            }
            Operation::ReadChange => {
                let waiting = self.waiting(ctx, subject, number)?;
                return self.read_change(state, &client, &repo, waiting).await;
            }
            Operation::CheckChange | Operation::CommitChange => {
                let waiting = self.waiting(ctx, subject, number)?;
                return self.change(ctx, &client, &repo, waiting).await;
            }
            Operation::CheckBase | Operation::RetryChecks | Operation::FixBase => {
                let waiting = self.waiting(ctx, subject, number)?;
                return self.base(ctx, &client, &repo, waiting).await;
            }
            Operation::SubmitReview => return self.submit_review(ctx, &client, &repo, (subject, number)).await,
            Operation::DismissReviews => return self.dismiss_reviews(state, &client, &repo, number).await,
            Operation::ForwardBase => return self.forward(state, &client, &repo, number).await,
            Operation::Approve => return self.approve(state, &client, &repo, number).await,
            Operation::SyncForks => return Err(Error::internal("sync_forks is about no pull request")),
            // Fails open: a GitHub blip must not stop work.
            Operation::CheckPrOpen => match client.pull(&repo, number).await {
                Ok(pr) => match state_of(&pr, &repo, number) {
                    PullState::Over(reason) => return Ok(Done::Cancel(reason)),
                    PullState::Open(state) => {
                        let policy = self.github.policy().await?;
                        let research = readiness::research_repositories(&pr, &repo, &policy.research_repositories);
                        json!({"state": state, "merged": false, "head_sha": text(&pr["head"]["sha"]), "research_repositories": research})
                    }
                },
                Err(error) => {
                    tracing::warn!(run = ctx.run_id, step = ctx.node, %error, "could not check the pull request");
                    json!({"state": "unknown", "merged": false, "checked": false})
                }
            },
        };
        Ok(Done::Result(result))
    }

    /// What comments, labels and merges are written with.
    async fn writer(&self, main: &Installation, repo: &Repo, number: u64) -> Result<Installation> {
        let app = self.as_app(Place::Pull(number));
        if app.is_none() {
            return Ok(main.clone());
        }
        let needs = if self.config.operation == Operation::Merge { Needs::COMMIT } else { Needs::TALK };
        Ok(self.github.writer(app, main, repo, &needs).await??)
    }

    /// The App of the step, for one write.
    fn as_app<'a>(&'a self, place: Place<'a>) -> Option<Use<'a>> {
        self.options.app.as_deref().map(|app| Use { app, workflow: Some(&self.workflow), place })
    }

    /// The Apps of a step that brings commits.
    fn writers<'a>(&'a self, place: Place<'a>) -> sync::Writers<'a> {
        let (app, fallback) = (self.options.app.as_deref(), self.options.fallback_app.as_deref());
        sync::Writers { github: &self.github, app, fallback, workflow: Some(&self.workflow), place }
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
        Ok(Duration::from_secs_f64(seconds.clamp(0.0, MAX_WAIT.as_secs_f64())))
    }

    /// Merge once the head commit is green. While checks are pending the step
    /// asks to be run again, holding no task.
    async fn merge(&self, state: &Object, client: &Installation, repo: &Repo, waiting: Waiting) -> Result<Done> {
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
        let every = self.every(state)?;
        let policy = self.github.policy().await?.auto_merge;
        let number = waiting.number;
        let writer = self.writer(client, repo, number).await?;
        let why = match merge::poll(client, &writer, repo, number, &policy, method).await? {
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
        let waited = waiting.seconds;
        waiting
            .later(every)
            .ok_or_else(|| Error::Conflict(format!("not merged: checks not green after {waited} s: {why}")))
    }

    /// Bring the pull request's branch up to date with its base branch.
    async fn sync(&self, ctx: &NodeContext, client: &Installation, repo: &Repo, mut waiting: Waiting) -> Result<Done> {
        let every = self.every(&ctx.state)?;
        let progress = waiting.progress.clone().unwrap_or_default();
        let writers = self.writers(Place::Head(waiting.number));
        let failed = match sync::look(client, &writers, repo, waiting.number, progress).await {
            Ok(sync::Look::Done(report)) => {
                let mut result = json!(report);
                result["rounds_left"] = self.rounds_left(ctx);
                return Ok(Done::Result(result));
            }
            Ok(sync::Look::Over(reason)) => return Ok(Done::Cancel(reason)),
            Ok(sync::Look::Again(progress)) => {
                waiting.progress = Some(progress);
                None
            }
            // The next look finds out how far this one came.
            Err(error) if error.error.is_transient() => Some(error.error),
            Err(error) => return Err(error.into()),
        };
        let waited = waiting.seconds;
        waiting.later(every).ok_or_else(|| {
            failed.unwrap_or_else(|| Error::Conflict(format!("GitHub did not update the branch within {waited} s")))
        })
    }

    /// Say whether the pull request can be merged, once GitHub knows.
    async fn check_mergeable(
        &self,
        state: &Object,
        client: &Installation,
        repo: &Repo,
        waiting: Waiting,
    ) -> Result<Done> {
        let every = self.every(state)?;
        let expected = self.config.expected_head_sha.as_ref().map(|template| render(Some(template), state));
        let base = self.config.expected_base_branch.as_ref().map(|template| render(Some(template), state));
        let config = self.github.config().await?;
        let policy = self.github.policy().await?;
        let question = readiness::Question {
            expected_head: expected.as_deref(),
            expected_base: base.as_deref(),
            wait_for_checks: self.config.wait_for_checks,
            research_in: &policy.research_in_public_repos,
            own_slug: config.as_ref().map(|c| c.app_slug.as_str()).unwrap_or_default(),
        };
        let so_far = match readiness::look(client, repo, waiting.number, &question).await {
            Ok(readiness::Look::Done(answer)) => {
                return Ok(Done::Result(answer.complete(client, repo, waiting.number).await))
            }
            Ok(readiness::Look::Over(reason)) => return Ok(Done::Cancel(reason)),
            Ok(readiness::Look::Wait(answer)) => Ok(answer),
            Err(error) if error.error.is_transient() => Err(error.error),
            Err(error) => return Err(error.into()),
        };
        let number = waiting.number;
        match waiting.later(every) {
            Some(later) => Ok(later),
            None => Ok(Done::Result(so_far?.complete(client, repo, number).await)),
        }
    }

    /// How often the step may still run in this run, for routes; null without
    /// `max_loops`.
    fn rounds_left(&self, ctx: &NodeContext) -> Value {
        json!(self.max_loops.map(|max| max.saturating_sub(ctx.visit)))
    }

    fn every(&self, state: &Object) -> Result<Duration> {
        self.seconds("poll_seconds", self.config.poll_seconds.as_ref(), state, self.config.operation.pace().1)
    }

    /// The wait the step is in, or a new one that begins now.
    fn waiting(&self, ctx: &NodeContext, subject: &Subject, number: u64) -> Result<Waiting> {
        if let Some(waiting) = Waiting::of(ctx) {
            return Ok(waiting);
        }
        let default = self.config.operation.pace().0;
        let wait = self.seconds("wait_seconds", self.config.wait_seconds.as_ref(), &ctx.state, default)?;
        let (until, subject) = (Utc::now() + wait, subject.clone());
        Ok(Waiting { until, seconds: wait.as_secs(), subject, number, progress: None })
    }
}

/// Scratch of a step between two looks. The pull request is part of it: a
/// parallel step that changes the state must not redirect the step.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Waiting {
    until: DateTime<Utc>,
    /// The whole wait, for the message.
    seconds: u64,
    subject: Subject,
    number: u64,
    /// How far `sync_branch` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<sync::Progress>,
}

impl Waiting {
    fn of(ctx: &NodeContext) -> Option<Self> {
        Self::deserialize(ctx.scratch.as_ref()?).ok()
    }

    /// Look again after `every`, at the latest when the time is over; `None`
    /// when it is.
    fn later(self, every: Duration) -> Option<Done> {
        let left = (self.until - Utc::now()).to_std().ok().filter(|left| !left.is_zero())?;
        Some(Done::Later(every.min(left).max(MIN_POLL), json!(self)))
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
        let subject = Waiting::of(&ctx).map_or_else(|| self.subject(&ctx.state), |waiting| waiting.subject);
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
