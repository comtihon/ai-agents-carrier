//! `operation: sync_forks` of the `github` step.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{WorkflowDefinition, WorkflowRef};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::update::{Look, Outcome, State, Task, Updater, Working};
use super::{Chosen, Selection};
use crate::github::apps::check_name;
use crate::github::router::Router;
use crate::shared::http::ApiError;
use crate::shared::steps::{flag, Recorder};

/// How often one fork is tried when GitHub does not answer.
const TRIES: u32 = 3;
const MAX_PARALLEL: usize = 10;
/// Shorter than a day: the next pass must not wait for this one.
const MAX_WAIT: f64 = 20.0 * 3600.0;

fn at_a_time() -> usize {
    2
}

fn wait() -> f64 {
    MAX_WAIT
}

fn poll() -> f64 {
    60.0
}

#[derive(Debug, Clone, Deserialize)]
struct Fields {
    /// Works on the pull request of a fork.
    workflow_id: String,
    /// Looks at what upstream changed in files that Actions run, before it is
    /// pushed. Without it every such change is left out.
    #[serde(default)]
    check_workflow_id: String,
    #[serde(default)]
    fallback_app: Option<String>,
    /// What the agents have to know about the update, before what carrier says
    /// about files that are left out; `{upstream.repo}`,
    /// `{upstream.name}`, `{upstream.sha}`, `{upstream.last_common}`,
    /// `{fork.repo}` and `{fork.target}` are filled in.
    #[serde(default)]
    brief: String,
    #[serde(default = "at_a_time")]
    max_parallel: usize,
    #[serde(default = "wait")]
    wait_seconds: f64,
    #[serde(default = "poll")]
    poll_seconds: f64,
    #[serde(default, deserialize_with = "flag")]
    ignore_errors: bool,
}

/// Works on every chosen fork, a few at a time.
pub(in crate::github) struct ForksNode {
    /// `None`: this carrier cannot start runs.
    router: Option<Arc<Router>>,
    selection: Selection,
    fields: Fields,
    /// The one the step is in.
    workflow: WorkflowRef,
    recorder: Recorder,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Waiting {
    chosen: Chosen,
    tries: u32,
}

/// Scratch between two looks.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Batch {
    until: DateTime<Utc>,
    waiting: VecDeque<Waiting>,
    working: Vec<Working>,
    done: Vec<Outcome>,
    /// GitHub takes no requests before.
    #[serde(default)]
    paused: Option<DateTime<Utc>>,
}

impl Batch {
    /// Whether `error` says that GitHub wants to be left alone for a while.
    /// Whatever is tried meanwhile fails as well, so nothing is.
    fn pause(&mut self, error: &ApiError) -> bool {
        let Some(wait) = error.wait else { return false };
        self.paused = Some(Utc::now() + wait);
        true
    }
}

impl ForksNode {
    pub fn new(step: &Step, workflow: &WorkflowDefinition, router: Option<Arc<Router>>) -> Result<Self> {
        let fields: Fields = step.parse()?;
        let invalid = |why: &str| Err(Error::Invalid(format!("sync_forks: {why}")));
        if fields.workflow_id.trim().is_empty() {
            return invalid("workflow_id is needed: the workflow that works on the pull requests");
        }
        if !(1..=MAX_PARALLEL).contains(&fields.max_parallel) {
            return invalid("max_parallel is a number from 1 to 10");
        }
        if !(1.0..=MAX_WAIT).contains(&fields.wait_seconds) || !(1.0..=3600.0).contains(&fields.poll_seconds) {
            return invalid("wait_seconds is at most 72000 and poll_seconds at most 3600");
        }
        fields.fallback_app.as_deref().map_or(Ok(()), check_name)?;
        let selection = Selection::of(&step.config)?;
        let recorder = Recorder::new(step, "github sync_forks".into(), fields.ignore_errors);
        Ok(Self { router, selection, fields, workflow: workflow.into(), recorder })
    }

    async fn begin(&self, router: &Router) -> Result<Batch> {
        let (chosen, silent) = self.selection.chosen(&router.github).await?;
        let failed =
            |why: String| Outcome::new("", State::Failed, Some(format!("GitHub lists no repositories of {why}")));
        Ok(Batch {
            until: Utc::now() + Duration::from_secs_f64(self.fields.wait_seconds),
            waiting: chosen.into_iter().map(|chosen| Waiting { chosen, tries: 0 }).collect(),
            working: Vec::new(),
            done: silent.into_iter().map(failed).collect(),
            paused: None,
        })
    }

    /// See what became of the runs, and take the next forks.
    async fn advance(&self, router: &Router, batch: &mut Batch) -> Result<()> {
        let updater = Updater {
            router,
            selection: &self.selection,
            workflow_id: self.fields.workflow_id.trim(),
            check_workflow_id: Some(self.fields.check_workflow_id.trim()).filter(|id| !id.is_empty()),
            fallback_app: self.fields.fallback_app.as_deref(),
            workflow: &self.workflow,
            brief: &self.fields.brief,
        };
        batch.paused = None;
        for working in std::mem::take(&mut batch.working) {
            if batch.paused.is_some() {
                batch.working.push(working);
                continue;
            }
            let run = router.runs.get(&working.run_id).await?;
            if run.as_ref().is_some_and(|run| !run.status.is_terminal()) {
                batch.working.push(working);
                continue;
            }
            if let Task::Check { listed } = working.task {
                // Its answer is read when the fork is looked at again.
                let chosen = Chosen { repo: working.repo, listed };
                batch.waiting.push_front(Waiting { chosen, tries: 0 });
                continue;
            }
            let Some(run) = run else {
                batch.done.push(Outcome::new(&working.repo, State::Failed, Some("its run was deleted".into())));
                continue;
            };
            match updater.after(&working, run.status).await {
                Ok(outcome) => batch.done.push(outcome),
                Err(error) if batch.pause(&error) => batch.working.push(working),
                Err(error) if error.error.is_transient() && Utc::now() < batch.until => batch.working.push(working),
                Err(error) => batch.done.push(Outcome::new(&working.repo, State::Failed, Some(error.to_string()))),
            }
        }
        let mut later = Vec::new();
        while batch.paused.is_none() && batch.working.len() < self.fields.max_parallel {
            let Some(Waiting { chosen, tries }) = batch.waiting.pop_front() else { break };
            match updater.look(&chosen).await {
                Ok(Look::Done(outcome)) => batch.done.push(outcome),
                Ok(Look::Working(working)) => batch.working.push(working),
                Err(error) if batch.pause(&error) => batch.waiting.push_front(Waiting { chosen, tries }),
                Err(error) if error.error.is_transient() && tries + 1 < TRIES => {
                    later.push(Waiting { chosen, tries: tries + 1 });
                }
                // One fork must not keep the others from their update.
                Err(error) => batch.done.push(Outcome::new(&chosen.repo, State::Failed, Some(error.to_string()))),
            }
        }
        batch.waiting.extend(later);
        Ok(())
    }

    fn finish(&self, ctx: &NodeContext, mut batch: Batch) -> Result<NodeOutcome, NodeError> {
        let late = || Some("there was no time left; the next pass goes on".to_owned());
        batch.done.extend(batch.waiting.iter().map(|w| Outcome::new(&w.chosen.repo, State::Skipped, late())));
        batch.done.extend(batch.working.iter().map(|w| Outcome::new(&w.repo, State::Skipped, late())));
        for outcome in &batch.done {
            tracing::info!(run = ctx.run_id, repo = outcome.repo, state = ?outcome.state, reason = outcome.reason, "fork");
        }
        let line = |outcome: &Outcome| format!("{} {}", outcome.repo, outcome.reason.as_deref().unwrap_or_default());
        let failed: Vec<String> = batch.done.iter().filter(|o| o.state == State::Failed).map(line).collect();
        let result = json!({ "forks": batch.done });
        if failed.is_empty() {
            return self.recorder.record(ctx, facts(), Ok(result));
        }
        let error = Error::Conflict(format!("{} not updated: {}", failed.len(), failed.join("; ")));
        let mut record = facts();
        record.extend([
            ("ok".to_owned(), Value::Bool(false)),
            ("result".to_owned(), result),
            ("error".to_owned(), error.to_string().into()),
        ]);
        self.recorder.fail(ctx, error, record)
    }
}

fn facts() -> Object {
    Object::from_iter([("operation".to_owned(), json!("sync_forks"))])
}

#[async_trait]
impl Node for ForksNode {
    async fn run(&self, ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        let Some(router) = &self.router else {
            return self.recorder.record(&ctx, facts(), Err(Error::Conflict("this carrier cannot start runs".into())));
        };
        let batch = match ctx.scratch.as_ref().and_then(|scratch| Batch::deserialize(scratch).ok()) {
            Some(batch) => Ok(batch),
            None => self.begin(router).await,
        };
        let advanced = async {
            let mut batch = batch?;
            self.advance(router, &mut batch).await?;
            Ok(batch)
        };
        let batch = match advanced.await {
            Ok(batch) => batch,
            Err(error) => return self.recorder.record(&ctx, facts(), Err(error)),
        };
        if (batch.working.is_empty() && batch.waiting.is_empty()) || Utc::now() >= batch.until {
            return self.finish(&ctx, batch);
        }
        let poll = Duration::from_secs_f64(self.fields.poll_seconds);
        let paused = batch.paused.and_then(|until| (until - Utc::now()).to_std().ok()).unwrap_or_default();
        Ok(NodeOutcome::again(poll.max(paused), json!(batch)))
    }
}
