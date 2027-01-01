//! The `git` step type.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_steps::triggers::TRIGGER_PAYLOAD;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::host::{GitHost, Wanted};
use super::page::{DEFAULT_LIMIT, LIMITS};
use super::read_change::{look, Look, Question};
use super::skip::SkipDiffs;
use crate::shared::json::{cut, text};
use crate::shared::steps::{flag, render, text_field, trigger_key, Recorder};

/// Seconds to wait altogether and between two looks, unless the step says.
const WAIT: f64 = 300.0;
const POLL: f64 = 15.0;
/// Longest wait of one step: it must not hold a run for days.
const MAX_WAIT: f64 = 7200.0;
/// Shortest time between two looks.
const MIN_POLL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    ReadChange,
}

impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReadChange => "read_change",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Config {
    operation: Operation,
    #[serde(default, deserialize_with = "text_field")]
    repo: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    number: Option<String>,
    /// `None` = any head will do; a template that finds nothing is not that.
    #[serde(default, deserialize_with = "text_field")]
    expected_head_sha: Option<String>,
    /// The same for the base branch.
    #[serde(default, deserialize_with = "text_field")]
    expected_base_branch: Option<String>,
    /// The characters of each text it makes.
    #[serde(default, deserialize_with = "text_field")]
    max_chars: Option<String>,
    #[serde(default)]
    skip_diffs: Option<SkipDiffs>,
    /// Whose reviews are carrier's. Not a template.
    #[serde(default, deserialize_with = "text_field")]
    app: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    wait_seconds: Option<String>,
    #[serde(default, deserialize_with = "text_field")]
    poll_seconds: Option<String>,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
}

/// `git`: reads a proposed change from the git host it is on.
pub struct GitStep {
    hosts: Vec<Arc<dyn GitHost>>,
}

impl GitStep {
    /// The step type. Without an event the first of `hosts` that is set up is
    /// asked.
    pub fn new(hosts: Vec<Arc<dyn GitHost>>) -> Self {
        Self { hosts }
    }
}

struct GitNode {
    /// Those the change can be on.
    hosts: Vec<Arc<dyn GitHost>>,
    /// Where the workflow's trigger publishes its event.
    event_keys: Vec<String>,
    config: Config,
    skip: SkipDiffs,
    recorder: Recorder,
}

fn event_key(host: &dyn GitHost, workflow: &WorkflowDefinition) -> String {
    let (kind, default) = host.trigger();
    trigger_key(workflow, kind, default)
}

impl StepType for GitStep {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "git", label: "Git", integration: None, trigger: false }
    }

    fn implicit_reads(&self, _: &Step, workflow: &WorkflowDefinition) -> Option<Vec<String>> {
        let events = self.hosts.iter().map(|host| event_key(&**host, workflow));
        Some(events.chain([TRIGGER_PAYLOAD.to_owned()]).collect())
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let config: Config = step.parse()?;
        let skip = config.skip_diffs.clone().unwrap_or_default();
        skip.check()?;
        if config.app.as_ref().is_some_and(|app| app.contains(['{', '}'])) {
            return Err(Error::Invalid("app is a fixed name, not a template".into()));
        }
        // The trigger of the workflow says where its events come from.
        let starts = |host: &&Arc<dyn GitHost>| ctx.workflow.steps.iter().any(|step| step.kind == host.trigger().0);
        let mut hosts: Vec<Arc<dyn GitHost>> = self.hosts.iter().filter(starts).cloned().collect();
        if hosts.is_empty() {
            hosts.clone_from(&self.hosts);
        }
        Ok(Arc::new(GitNode {
            event_keys: hosts.iter().map(|host| event_key(&**host, ctx.workflow)).collect(),
            hosts,
            recorder: Recorder::new(step, format!("git {}", config.operation.as_str()), config.ignore_errors),
            config,
            skip,
        }))
    }
}

/// What a step reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Subject {
    repo: String,
    number: String,
}

enum Done {
    Result(Value),
    /// The change is over: end the run.
    Cancel(String),
    /// Look again after this time.
    Later(Duration),
}

/// Scratch of a step between two looks. The change is part of it: a parallel
/// step that changes the state must not redirect the step.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Waiting {
    until: DateTime<Utc>,
    subject: Subject,
}

impl Waiting {
    /// Look again after `every`, at the latest when the time is over; `None`
    /// when it is.
    fn later(&self, every: Duration) -> Option<Duration> {
        let left = (self.until - Utc::now()).to_std().ok().filter(|left| !left.is_zero())?;
        Some(every.min(left).max(MIN_POLL))
    }
}

fn seconds(name: &str, template: Option<&String>, state: &Object, default: f64) -> Result<Duration> {
    let raw = render(template, state);
    let seconds = if raw.is_empty() { Some(default) } else { raw.parse().ok().filter(|s: &f64| s.is_finite()) };
    let seconds = seconds.ok_or_else(|| Error::Invalid(format!("{name} is not a number: '{}'", cut(&raw, 40))))?;
    Ok(Duration::from_secs_f64(seconds.clamp(0.0, MAX_WAIT)))
}

impl GitNode {
    fn event<'a>(&self, state: &'a Object) -> &'a Value {
        let is_event = |key: &str| state.get(key).filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        let keys = self.event_keys.iter().map(String::as_str).chain([TRIGGER_PAYLOAD]);
        keys.into_iter().find_map(is_event).unwrap_or(&Value::Null)
    }

    async fn host(&self) -> Result<&dyn GitHost> {
        for host in &self.hosts {
            if host.is_configured().await? {
                return Ok(&**host);
            }
        }
        let names: Vec<&str> = self.hosts.iter().map(|host| host.name()).collect();
        Err(Error::Conflict(format!(
            "no git host to read the change from: {} is not configured on this carrier, or turned off",
            names.join(" or ")
        )))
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
        }
    }

    fn max_chars(&self, state: &Object) -> Result<usize> {
        let raw = render(self.config.max_chars.as_ref(), state);
        if raw.is_empty() {
            return Ok(DEFAULT_LIMIT);
        }
        let (least, most) = (LIMITS.start(), LIMITS.end());
        raw.parse().ok().filter(|limit| LIMITS.contains(limit)).ok_or_else(|| {
            Error::Invalid(format!("max_chars must be a number from {least} to {most}, not '{}'", cut(&raw, 40)))
        })
    }

    async fn read(&self, state: &Object, subject: &Subject) -> Result<Look> {
        let Subject { repo, number } = subject;
        if repo.is_empty() || number.is_empty() {
            return Err(Error::Invalid(
                "no repository or number of a change: the run was not started by an event of a git host (a run \
                 started by hand has none); set repo and number on the step"
                    .into(),
            ));
        }
        let of = |template: &Option<String>| template.as_ref().map(|template| render(Some(template), state));
        let (head, base) = (of(&self.config.expected_head_sha), of(&self.config.expected_base_branch));
        let question = Question {
            repo,
            number,
            expected_head: head.as_deref(),
            expected_base: base.as_deref(),
            limit: self.max_chars(state)?,
            skip: &self.skip,
        };
        let app = self.config.app.as_deref().map(str::trim).filter(|app| !app.is_empty());
        let wanted = Wanted { repo, number, event: self.event(state), app };
        let change = self.host().await?.open(&wanted).await?;
        look(&*change, &question).await
    }

    /// The wait the step is in, or a new one that begins now.
    fn waiting(&self, ctx: &NodeContext) -> Result<Waiting> {
        if let Some(waiting) = ctx.scratch.as_ref().and_then(|scratch| Waiting::deserialize(scratch).ok()) {
            return Ok(waiting);
        }
        let wait = seconds("wait_seconds", self.config.wait_seconds.as_ref(), &ctx.state, WAIT)?;
        Ok(Waiting { until: Utc::now() + wait, subject: self.subject(&ctx.state) })
    }

    async fn act(&self, state: &Object, waiting: &Waiting) -> Result<Done> {
        let every = seconds("poll_seconds", self.config.poll_seconds.as_ref(), state, POLL)?;
        match self.read(state, &waiting.subject).await {
            Ok(Look::Done(result)) => Ok(Done::Result(result)),
            Ok(Look::Over(reason)) => Ok(Done::Cancel(reason)),
            Err(error) if error.is_transient() => waiting.later(every).map(Done::Later).ok_or(error),
            Err(error) => Err(error),
        }
    }
}

#[async_trait]
impl Node for GitNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let facts = |subject: &Subject| {
            let number = subject.number.parse::<u64>().map_or_else(|_| json!(subject.number), |number| json!(number));
            Object::from_iter([
                ("operation".to_owned(), json!(self.config.operation.as_str())),
                ("repo".to_owned(), json!(subject.repo)),
                ("number".to_owned(), number),
            ])
        };
        let waiting = match self.waiting(&ctx) {
            Ok(waiting) => waiting,
            Err(error) => return self.recorder.record(&ctx, facts(&self.subject(&ctx.state)), Err(error)),
        };
        let result = match self.act(&ctx.state, &waiting).await {
            Ok(Done::Cancel(reason)) => return Err(NodeError::CancelRun(reason)),
            Ok(Done::Later(after)) => return Ok(NodeOutcome::again(after, json!(waiting))),
            Ok(Done::Result(result)) => Ok(result),
            Err(error) => Err(error),
        };
        self.recorder.record(&ctx, facts(&waiting.subject), result)
    }
}
