//! One look at one fork, up to the start of a run, and what became of it.

use carrier_core::model::RunStatus;
use carrier_core::Value;
use serde::{Deserialize, Serialize};

use super::gate::{Passage, Question};
use super::issue::Asked;
use super::{Chosen, Fork, Lag, Selection, Tip};
use crate::github::api::{Installation, Repo};
use crate::github::router::Router;
use crate::github::sync::{Commits, News, Writers};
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
    /// A person has to look at the pull request or the issue.
    NeedsPerson,
    /// Somebody closed the pull request without merging it, or the issue.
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
    /// Where carrier asks whether files that Actions run may come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

impl Outcome {
    pub fn new(repo: &str, state: State, reason: impl Into<Option<String>>) -> Self {
        Self { repo: repo.to_owned(), state, reason: reason.into(), pull_request: None, issue: None, run_id: None }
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
    /// See [`Outcome::issue`].
    pub issue: Option<String>,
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

/// How far an attempt to bring one commit of upstream came.
pub(super) enum Step {
    Look(Look),
    /// A person has to decide first. The pull request that is open has less.
    Blocked(Question, Option<Value>),
}

/// What every fork of a step has in common.
pub(super) struct Updater<'a> {
    pub router: &'a Router,
    pub selection: &'a Selection,
    pub workflow_id: &'a str,
    /// Looks at files Actions run before they are pushed.
    pub check_workflow_id: Option<&'a str>,
    pub fallback_app: Option<&'a str>,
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
    /// A person let exactly this commit through.
    pub is_allowed: bool,
}

impl Lagging {
    pub fn done(&self, state: State, reason: impl Into<Option<String>>) -> Look {
        Look::Done(Outcome::new(self.fork.repo.as_str(), state, reason))
    }

    /// What is done about `pr`.
    pub fn done_on(&self, pr: &Value, state: State, reason: impl Into<Option<String>>) -> Look {
        Look::Done(Outcome::new(self.fork.repo.as_str(), state, reason).with_pull(pr))
    }

    /// The same as if upstream were at its earlier commit `sha`; `None` when
    /// the target has that.
    async fn at(&self, sha: &str, is_allowed: bool) -> ApiResult<Option<Self>> {
        let Self { client, fork, tip, commits, has_changes, listed, .. } = self;
        let compared = client.compare(&fork.repo, sha, &commits.ours).await?;
        Ok((compared.behind > 0).then(|| Self {
            client: client.clone(),
            fork: fork.clone(),
            tip: Tip { sha: sha.to_owned(), ..tip.clone() },
            commits: Commits { base: compared.merge_base, ours: commits.ours.clone(), theirs: sha.to_owned() },
            has_changes: *has_changes,
            listed: *listed,
            is_allowed,
        }))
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
        let Lag { tip, commits, behind, has_changes } = match fork.lag(&client).await? {
            Ok(lag) => lag,
            Err(why) => return done(State::Failed, Some(why)),
        };
        let listed = chosen.listed;
        let lagging = Lagging { client, fork, tip, commits, has_changes, listed, is_allowed: false };
        let step = if behind == 0 {
            Step::Look(lagging.done(State::UpToDate, None))
        } else if !has_changes && !listed {
            let why = "it has no changes of its own; list it to update it as well";
            Step::Look(lagging.done(State::Skipped, Some(why.into())))
        } else {
            self.bring(&lagging).await?
        };
        match step {
            Step::Blocked(question, pr) => self.blocked(&lagging, &question, pr.as_ref()).await,
            Step::Look(look) => {
                let is_checked_now = matches!(&look, Look::Working(Working { task: Task::Check { .. }, .. }));
                if !is_checked_now {
                    self.settle(&lagging).await?;
                }
                Ok(look)
            }
        }
    }

    async fn bring(&self, lagging: &Lagging) -> ApiResult<Step> {
        let Lagging { client, fork, tip, commits, .. } = lagging;
        // Nothing of its own can be lost or broken.
        if !lagging.has_changes && fork.is_writable(client).await? {
            let news = News::read(client, &fork.repo, commits).await?;
            if let Some(step) = self.halted(lagging, &news, None).await? {
                return Ok(step);
            }
            let message = format!("Merge {} of {}", tip.name, tip.repo);
            let brought = news.bring((client, &self.writers()), &fork.repo, &fork.target, &message).await?;
            return Ok(Step::Look(match brought {
                Ok(()) => lagging.done(State::Updated, None),
                Err(why) => lagging.done(State::Failed, Some(why)),
            }));
        }
        self.through_pull_request(lagging).await
    }

    /// Why `news` may not be pushed now; `None`: it may.
    pub async fn halted(&self, lagging: &Lagging, news: &News, pr: Option<&Value>) -> ApiResult<Option<Step>> {
        Ok(match self.gate(lagging, news).await? {
            Passage::Go => None,
            Passage::Ask(question) => Some(Step::Blocked(question, pr.cloned())),
            Passage::Wait(run_id) => {
                let repo = lagging.fork.repo.as_str().to_owned();
                let task = Task::Check { listed: lagging.listed };
                Some(Step::Look(Look::Working(Working { run_id, repo, task, issue: None })))
            }
        })
    }

    /// Ask a person about upstream's latest commit, and go on with what was
    /// let through before it.
    async fn blocked(&self, lagging: &Lagging, question: &Question, pr: Option<&Value>) -> ApiResult<Look> {
        let asked = self.ask(lagging, question).await?;
        let allowed = asked.as_ref().map(|asked| asked.allowed.as_slice()).unwrap_or_default();
        let url = asked.as_ref().ok().map(|asked| asked.url.clone());
        if let Some(earlier) = self.let_through(lagging, allowed, pr).await? {
            return Ok(match self.bring(&earlier).await? {
                Step::Look(Look::Working(working)) => Look::Working(Working { issue: url, ..working }),
                Step::Look(Look::Done(outcome)) => Look::Done(Outcome { issue: url, ..outcome }),
                Step::Blocked(question, _) => lagging.done(State::NeedsPerson, Some(question.why)),
            });
        }
        let (state, reason) = match &asked {
            Ok(Asked { is_declined: true, .. }) => {
                (State::Declined, "somebody closed the issue about files Actions run; another change opens it again")
            }
            Ok(_) => (State::NeedsPerson, "upstream changed files Actions run; the issue says how to let them through"),
            Err(why) => (State::Failed, why.as_str()),
        };
        let outcome = Outcome::new(lagging.fork.repo.as_str(), state, Some(reason.to_owned()));
        let outcome = pr.map_or(outcome.clone(), |pr| outcome.with_pull(pr));
        Ok(Look::Done(Outcome { issue: url, ..outcome }))
    }

    /// The latest commit of upstream that may come: the one people `allowed`,
    /// or what the open pull request has.
    async fn let_through(
        &self,
        lagging: &Lagging,
        allowed: &[String],
        pr: Option<&Value>,
    ) -> ApiResult<Option<Lagging>> {
        let Lagging { client, fork, tip, .. } = lagging;
        let head = pr.map(|pr| text(&pr["head"]["sha"]));
        for sha in allowed.iter().rev() {
            // Upstream may have replaced it since; then nobody allowed what is there now.
            let is_upstream = *sha == tip.sha
                || match client.compare(&fork.repo, sha, &tip.sha).await {
                    Ok(compared) => compared.behind == 0,
                    Err(error) if error.is(404) => false,
                    Err(error) => return Err(error),
                };
            let is_in_pull = match &head {
                Some(head) => client.compare(&fork.repo, sha, head).await?.behind == 0,
                None => false,
            };
            if is_upstream && !is_in_pull {
                if let Some(earlier) = lagging.at(sha, true).await? {
                    return Ok(Some(earlier));
                }
            }
        }
        let Some(head) = head else { return Ok(None) };
        let common = client.compare(&fork.repo, &tip.sha, &head).await?.merge_base;
        lagging.at(&common, false).await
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
        Ok(Outcome { run_id: Some(working.run_id.clone()), issue: working.issue.clone(), ..outcome })
    }

    pub fn writers(&self) -> Writers<'_> {
        Writers { github: &self.router.github, app: None, fallback: self.fallback_app }
    }
}
