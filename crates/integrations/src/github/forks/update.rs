//! One look at one fork, up to the start of a run, and what became of it.

use carrier_core::model::{RunStatus, WorkflowRef};
use carrier_core::Value;
use serde::{Deserialize, Serialize};

use super::{Chosen, Fork, Lag, Selection, Tip};
use crate::github::api::{Installation, Repo};
use crate::github::limits::Place;
use crate::github::router::Router;
use crate::github::sync::{Commits, Writers};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

/// How a fork stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    /// Upstream has nothing new.
    UpToDate,
    /// The target has everything now.
    Updated,
    /// Validated; the pull request is to be merged.
    Ready,
    /// A person has to look at the pull request.
    NeedsPerson,
    /// Somebody closed the pull request without merging it.
    Declined,
    /// Not touched; the reason says why.
    Skipped,
    Failed,
}

/// What became of a fork.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Outcome {
    pub repo: String,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

impl Outcome {
    pub fn new(repo: &str, state: State, reason: impl Into<Option<String>>) -> Self {
        Self { repo: repo.to_owned(), state, reason: reason.into(), pull_request: None, run_id: None }
    }

    pub fn with_pull(self, pr: &Value) -> Self {
        Self { pull_request: Some(text(&pr["html_url"])), ..self }
    }
}

/// A run that works on a fork.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Working {
    pub run_id: String,
    pub repo: String,
    pub task: Task,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Task {
    /// Looks at what Actions would run; the fork is looked at again after it.
    Check { listed: bool },
    /// Works on the pull request.
    Update { number: u64, target: String, upstream: String },
}

pub(super) enum Look {
    Done(Outcome),
    Working(Working),
}

/// What every fork of a step has in common.
pub(super) struct Updater<'a> {
    pub router: &'a Router,
    pub selection: &'a Selection,
    pub workflow_id: &'a str,
    /// Looks at files Actions run before they are pushed.
    pub check_workflow_id: Option<&'a str>,
    pub fallback_app: Option<&'a str>,
    /// The workflow that names it.
    pub workflow: &'a WorkflowRef,
    pub brief: &'a str,
}

/// A fork that lacks something, and the commits this is about.
pub(super) struct Lagging {
    pub client: Installation,
    pub fork: Fork,
    pub tip: Tip,
    /// The target as `ours`.
    pub commits: Commits,
    pub has_changes: bool,
    /// Somebody chose the fork by name.
    pub listed: bool,
}

impl Lagging {
    pub fn done(&self, state: State, reason: impl Into<Option<String>>) -> Look {
        Look::Done(Outcome::new(self.fork.repo.as_str(), state, reason))
    }

    /// What is done about `pr`.
    pub fn done_on(&self, pr: &Value, state: State, reason: impl Into<Option<String>>) -> Look {
        Look::Done(Outcome::new(self.fork.repo.as_str(), state, reason).with_pull(pr))
    }
}

impl Updater<'_> {
    pub async fn look(&self, chosen: &Chosen) -> ApiResult<Look> {
        let repo = Repo::parse(&chosen.repo)?;
        let done = |state, reason: Option<String>| Ok(Look::Done(Outcome::new(repo.as_str(), state, reason)));
        let client = self.router.github.client_for("", repo.as_str()).await?;
        let fork = match self.selection.read(&client, &repo).await? {
            Ok(fork) => fork,
            // Nobody else would notice a wrong name in the list.
            Err(why) => return done(if chosen.listed { State::Failed } else { State::Skipped }, Some(why)),
        };
        if let Some(why) = self.router.github.changed_upstream(&fork, true).await? {
            return done(State::NeedsPerson, Some(why));
        }
        let Lag { tip, commits, behind, has_changes } = match fork.lag(&client).await? {
            Ok(lag) => lag,
            Err(why) => return done(State::Failed, Some(why)),
        };
        let lagging = Lagging { client, fork, tip, commits, has_changes, listed: chosen.listed };
        if behind == 0 {
            return Ok(lagging.done(State::UpToDate, None));
        }
        if !has_changes && !chosen.listed {
            let why = "it has no changes of its own; list it to update it as well";
            return Ok(lagging.done(State::Skipped, Some(why.into())));
        }
        self.bring(&lagging).await
    }

    async fn bring(&self, lagging: &Lagging) -> ApiResult<Look> {
        let Lagging { client, fork, tip, commits, has_changes, .. } = lagging;
        if *has_changes || !fork.is_writable(client).await? {
            return self.through_pull_request(lagging).await;
        }
        let news = match self.news(lagging, commits).await? {
            Ok(news) => news,
            Err(look) => return Ok(look),
        };
        if !news.is_whole() {
            // The fork gets something upstream never had, so it has to be validated.
            return self.through_pull_request(lagging).await;
        }
        // Nothing of its own can be lost or broken.
        let message = format!("Merge {} of {}", tip.name, tip.repo);
        let brought =
            news.bring((client, &self.writers(&fork.target, &fork.target)), &fork.repo, &fork.target, &message).await?;
        Ok(match brought {
            Ok(_) => lagging.done(State::Updated, None),
            Err(why) => lagging.done(State::Failed, Some(why)),
        })
    }

    /// How a fork stands whose update has ended.
    pub async fn after(&self, working: &Working, status: RunStatus) -> ApiResult<Outcome> {
        let Task::Update { number, target, upstream } = &working.task else {
            return Ok(Outcome::new(&working.repo, State::Skipped, None));
        };
        let repo = Repo::parse(&working.repo)?;
        let client = self.router.github.client_for("", repo.as_str()).await?;
        let target = client.branch_sha(&repo, target).await?;
        let pr = client.pull(&repo, *number).await?;
        let (state, reason) = if client.compare(&repo, upstream, &target).await?.behind == 0 {
            (State::Updated, None)
        } else if text(&pr["state"]) == "closed" {
            (State::Declined, Some("somebody closed the pull request"))
        } else if status != RunStatus::Completed {
            (State::Failed, Some("its run did not complete"))
        } else {
            self.verdict(&client, &repo, (&pr, &target, upstream)).await?
        };
        let outcome = Outcome::new(repo.as_str(), state, reason.map(str::to_owned)).with_pull(&pr);
        Ok(Outcome { run_id: Some(working.run_id.clone()), ..outcome })
    }

    /// Who brings the branch `written` something for `base`.
    pub fn writers<'a>(&'a self, base: &'a str, written: &'a str) -> Writers<'a> {
        let place = Place::Branch { base, written };
        let (fallback, workflow) = (self.fallback_app, Some(self.workflow));
        Writers { github: &self.router.github, app: None, fallback, workflow, place }
    }
}
