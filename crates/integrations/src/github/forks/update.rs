//! One look at one fork, up to the start of a run.

use std::time::Duration;

use carrier_core::model::RunStatus;
use carrier_core::ports::StartRun;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::{Chosen, Fork, Lag, Selection, Tip, BRANCH};
use crate::github::api::{encoded, Installation, NewPull, Repo};
use crate::github::apps::Needs;
use crate::github::events::{label_names, EventKind, GitHubEvent};
use crate::github::router::{attempt_key, head_key, Router};
use crate::github::sync::{Commits, Writers};
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

const APPROVED: &str = "carrier-approved";
const NEEDS_PERSON: &str = "carrier-needs-human";
/// How often a run for the same two commits is tried when it breaks off.
const ATTEMPTS: u64 = 3;
/// Runs for one pull request. Upstream moves on every day; work nobody merges
/// must not go on for ever.
const MAX_RUNS: u32 = 10;
const REMEMBER: Duration = Duration::from_secs(90 * 24 * 3600);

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

impl Working {
    pub fn repo(&self) -> &str {
        &self.repo
    }
}

impl Outcome {
    pub fn new(repo: &str, state: State, reason: impl Into<Option<String>>) -> Self {
        Self { repo: repo.to_owned(), state, reason: reason.into(), pull_request: None, run_id: None }
    }

    fn with_pull(self, pr: &Value) -> Self {
        Self { pull_request: Some(text(&pr["html_url"])), ..self }
    }
}

/// A run that works on a fork.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Working {
    pub run_id: String,
    repo: String,
    number: u64,
    target: String,
    upstream: String,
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
    pub fallback_app: Option<&'a str>,
    pub brief: &'a str,
}

/// A fork that lacks something, and the commits this is about.
struct Lagging {
    client: Installation,
    fork: Fork,
    tip: Tip,
    /// The target as `ours`.
    commits: Commits,
}

impl Updater<'_> {
    pub async fn look(&self, chosen: &Chosen) -> Result<Look> {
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
        if behind == 0 {
            return done(State::UpToDate, None);
        }
        let is_behind_only = commits.base == commits.ours;
        let lagging = Lagging { client, fork, tip, commits };
        if has_changes {
            return self.through_pull_request(&lagging).await;
        }
        if !chosen.listed {
            return done(State::Skipped, Some("it has no changes of its own; list it to update it as well".into()));
        }
        // Nothing of its own can be lost or broken.
        if lagging.fork.is_writable(&lagging.client).await? {
            self.move_target(&lagging, is_behind_only).await?;
            return done(State::Updated, None);
        }
        let (pr, is_current) = match self.pull_request(&lagging).await? {
            Ok(found) => found,
            Err(outcome) => return Ok(Look::Done(outcome)),
        };
        let number = pr["number"].as_u64().unwrap_or_default();
        let is_approved = label_names(&pr).iter().any(|label| label == APPROVED);
        if is_approved && !is_current {
            // An approval counts only when it is newer than the head commit.
            lagging.client.remove_label(&repo, number, APPROVED).await?;
        }
        if !(is_approved && is_current) {
            lagging.client.add_labels(&repo, number, &[APPROVED.to_owned()]).await?;
        }
        Ok(Look::Done(Outcome::new(repo.as_str(), State::Ready, None).with_pull(&pr)))
    }

    /// How a fork stands whose run is over.
    pub async fn after(&self, working: &Working, status: RunStatus) -> Result<Outcome> {
        let repo = Repo::parse(&working.repo)?;
        let client = self.router.github.client_for("", repo.as_str()).await?;
        let target = client.branch_sha(&repo, &working.target).await?;
        let pr = client.pull(&repo, working.number).await?;
        let labels = label_names(&pr);
        let has = |name: &str| labels.iter().any(|label| label == name);
        let (state, reason) = if client.compare(&repo, &working.upstream, &target).await?.behind == 0 {
            (State::Updated, None)
        } else if text(&pr["state"]) == "closed" {
            (State::Declined, Some("somebody closed the pull request".into()))
        } else if status != RunStatus::Completed {
            (State::Failed, Some("its run did not complete".into()))
        } else if has(APPROVED) {
            (State::Ready, None)
        } else if has(NEEDS_PERSON) {
            (State::NeedsPerson, Some("the pull request says what is needed".into()))
        } else {
            (State::Failed, Some("its run ended without a result; an older version of the workflow does not know updates of forks: reset it"
                .into()))
        };
        let outcome = Outcome::new(repo.as_str(), state, reason).with_pull(&pr);
        Ok(Outcome { run_id: Some(working.run_id.clone()), ..outcome })
    }

    fn writers(&self) -> Writers<'_> {
        Writers { github: &self.router.github, app: None, fallback: self.fallback_app }
    }

    /// Give a target without changes of its own what upstream has.
    async fn move_target(&self, lagging: &Lagging, forward: bool) -> Result<()> {
        let Lagging { client, fork, tip, commits } = lagging;
        let message = format!("Merge {} of {}", tip.name, tip.repo);
        let write = |writer: Installation| {
            let message = &message;
            async move {
                if forward {
                    writer.move_branch(&fork.repo, &fork.target, &tip.sha).await
                } else {
                    writer.merge_into(&fork.repo, &fork.target, &tip.sha, message).await
                }
            }
        };
        Ok(self.writers().write(client, &fork.repo, commits, write).await?)
    }

    /// Hand the update to the workflow, unless it dealt with these two commits.
    async fn through_pull_request(&self, lagging: &Lagging) -> Result<Look> {
        let Lagging { client, fork, tip, commits } = lagging;
        let (pr, is_current) = match self.pull_request(lagging).await? {
            Ok(found) => found,
            Err(outcome) => return Ok(Look::Done(outcome)),
        };
        let number = pr["number"].as_u64().ok_or_else(|| Error::Upstream("GitHub gave no pull request".into()))?;
        let working = |run_id: String| {
            Ok(Look::Working(Working {
                run_id,
                repo: fork.repo.as_str().to_owned(),
                number,
                target: fork.target.clone(),
                upstream: tip.sha.clone(),
            }))
        };
        let done = |state, reason: Option<String>| {
            Ok(Look::Done(Outcome::new(fork.repo.as_str(), state, reason).with_pull(&pr)))
        };
        let pull = head_key(fork.repo.as_str(), number, "");
        if let Some(run) = self.router.runs.find_active_by_dedup_prefix(self.workflow_id, &pull).await? {
            return working(run.id);
        }
        let labels = label_names(&pr);
        let needs_person = labels.iter().any(|label| label == NEEDS_PERSON);
        if is_current && !needs_person && labels.iter().any(|label| label == APPROVED) && pr["mergeable"] != false {
            return done(State::Ready, None);
        }
        let work = format!("{}:onto-{}", head_key(fork.repo.as_str(), number, &tip.sha), commits.ours);
        let Some(key) = self.free_key(&work).await? else {
            let why = "the last run ended without an update, and nothing changed since; see the pull request";
            return done(State::NeedsPerson, Some(why.into()));
        };
        if !self.may_run_again(&pull).await? {
            let why = format!("{MAX_RUNS} runs worked on the pull request already; merge or close it");
            return done(State::NeedsPerson, Some(why));
        }
        let run_id = self.start(lagging, &pr, key).await?;
        if needs_person {
            // It gets the label again if that run does not solve it either.
            client.remove_label(&fork.repo, number, NEEDS_PERSON).await?;
        }
        working(run_id)
    }

    /// The open pull request with everything upstream has, and whether it had
    /// that before; else why there is none.
    async fn pull_request(&self, lagging: &Lagging) -> Result<Result<(Value, bool), Outcome>> {
        let Lagging { client, fork, tip, .. } = lagging;
        let repo = &fork.repo;
        let is_ours = |pr: &&Value| {
            text(&pr["head"]["ref"]).starts_with(BRANCH)
                && text(&pr["head"]["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
                && text(&pr["base"]["ref"]) == fork.target
        };
        let open = client.open_pulls(repo).await?;
        let Some(number) = open.iter().find(is_ours).and_then(|pr| pr["number"].as_u64()) else {
            return self.open_pull_request(lagging, &open).await;
        };
        let pr = client.pull(repo, number).await?;
        let (branch, head) = (text(&pr["head"]["ref"]), text(&pr["head"]["sha"]));
        let compared = client.compare(repo, &tip.sha, &head).await?;
        if compared.behind == 0 {
            return Ok(Ok((pr, true)));
        }
        let active = head_key(repo.as_str(), number, "");
        if self.router.runs.find_active_by_dedup_prefix(self.workflow_id, &active).await?.is_some() {
            // Its next pass brings the rest.
            return Ok(Ok((pr, true)));
        }
        let forward = compared.merge_base == head;
        let commits = Commits { base: compared.merge_base, ours: head, theirs: tip.sha.clone() };
        let message = format!("Merge {} of {} into {branch}", tip.name, tip.repo);
        let write = |writer: Installation| {
            let (branch, message) = (&branch, &message);
            async move {
                if forward {
                    writer.move_branch(repo, branch, &tip.sha).await
                } else {
                    writer.merge_into(repo, branch, &tip.sha, message).await
                }
            }
        };
        match self.writers().write(client, repo, &commits, write).await {
            Ok(()) => Ok(Ok((client.pull(repo, number).await?, false))),
            Err(error) if error.is(409) => {
                let why = "upstream has changes that conflict with the open pull request; finish or close it first";
                Ok(Err(Outcome::new(repo.as_str(), State::NeedsPerson, Some(why.to_owned())).with_pull(&pr)))
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn open_pull_request(&self, lagging: &Lagging, open: &[Value]) -> Result<Result<(Value, bool), Outcome>> {
        let Lagging { client, fork, tip, commits } = lagging;
        let repo = &fork.repo;
        let branch = format!("{BRANCH}{}", tip.sha.chars().take(12).collect::<String>());
        if let Some(closed) = client.unmerged_pull(repo, &branch).await? {
            let why = "somebody closed the pull request; the next change of upstream opens a new one";
            return Ok(Err(Outcome::new(repo.as_str(), State::Declined, Some(why.to_owned())).with_pull(&closed)));
        }
        self.remove_merged(lagging, &branch, open).await?;
        let create = |writer: Installation| {
            let branch = &branch;
            async move { writer.create_branch(repo, branch, &tip.sha).await.map(drop) }
        };
        match self.writers().write(client, repo, commits, create).await {
            // An earlier pass came as far as this.
            Err(error) if error.is(422) && client.branch_sha(repo, &branch).await.is_ok() => {}
            other => other?,
        }
        let opener = self.router.github.writer(None, client, repo, &Needs::REVIEW).await?.map_err(Error::Conflict)?;
        let body = format!(
            "carrier brings {} up to date with `{}` of {}. It merges, resolves conflicts and validates on this \
             branch; `{}` changes only when all of that is done.\n\nTo leave this update out, close the pull request.",
            fork.target, tip.name, tip.repo, fork.target,
        );
        let title = format!("Merge {} of {}", tip.name, tip.repo);
        let pull = NewPull { title, head: branch, base: fork.target.clone(), body, draft: false };
        Ok(Ok((opener.create_pull(repo, &pull).await?, false)))
    }

    /// Delete the branches of earlier updates that the target has.
    async fn remove_merged(&self, lagging: &Lagging, new: &str, open: &[Value]) -> ApiResult<()> {
        let Lagging { client, fork, commits, .. } = lagging;
        for (branch, sha) in client.branches_like(&fork.repo, BRANCH).await? {
            let is_used = branch == new || open.iter().any(|pr| pr["head"]["ref"] == branch.as_str());
            if !is_used && client.compare(&fork.repo, &sha, &commits.ours).await?.behind == 0 {
                client.delete_branch(&fork.repo, &branch).await?;
            }
        }
        Ok(())
    }

    /// The key of a new run for `work`. A completed run has decided; one that
    /// broke off is tried again a few times.
    async fn free_key(&self, work: &str) -> Result<Option<String>> {
        for attempt in 0..ATTEMPTS {
            let key = attempt_key(work, attempt);
            match self.router.runs.find_by_dedup_key(self.workflow_id, &key).await? {
                None => return Ok(Some(key)),
                Some(run) if matches!(run.status, RunStatus::Cancelled | RunStatus::Failed) => {}
                Some(_) => return Ok(None),
            }
        }
        Ok(None)
    }

    async fn may_run_again(&self, pull: &str) -> Result<bool> {
        for number in 1..=MAX_RUNS {
            if self.router.github.claims.claim(&format!("fork:{pull}{number}"), REMEMBER).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn start(&self, lagging: &Lagging, pr: &Value, key: String) -> Result<String> {
        let Lagging { fork, tip, commits, .. } = lagging;
        let mut event = GitHubEvent::new(EventKind::PullRequest, fork.repo.as_str());
        event.set_pull_request(pr);
        event.action = "synchronize".into();
        let upstream = json!({"repo": tip.repo, "name": tip.name, "sha": tip.sha, "last_common": commits.base});
        let facts = Object::from_iter([
            ("upstream".to_owned(), upstream.clone()),
            ("fork".to_owned(), json!({"repo": fork.repo.as_str(), "target": fork.target})),
        ]);
        let mut payload = event.to_object();
        payload.insert("upstream".into(), upstream);
        payload.insert("brief".into(), carrier_expr::render(self.brief, &facts).into());
        let info = json!({"source": "github", "event": "fork_update", "triggered_at": Utc::now().to_rfc3339()});
        let request = StartRun {
            workflow_id: self.workflow_id.to_owned(),
            user_request: event.request_text(),
            state: Object::from_iter([
                ("trigger_payload".to_owned(), payload.into()),
                ("trigger_info".to_owned(), info),
            ]),
            pr_head_dedup_key: Some(key.clone()),
            ..StartRun::default()
        };
        match self.router.starter.start(request).await {
            Err(Error::Conflict(why)) => {
                // Started by a pass that broke off before it could say so.
                let known = self.router.runs.find_by_dedup_key(self.workflow_id, &key).await?;
                known.map(|run| run.id).ok_or_else(|| {
                    Error::Conflict(format!("the workflow '{}' cannot be started: {why}", self.workflow_id))
                })
            }
            other => other,
        }
    }
}

impl Installation {
    /// A closed pull request from `branch` that was not merged.
    async fn unmerged_pull(&self, repo: &Repo, branch: &str) -> ApiResult<Option<Value>> {
        let owner = repo.as_str().split('/').next().unwrap_or_default();
        let path =
            format!("/repos/{}/pulls?state=closed&head={}", repo.as_str(), encoded(&format!("{owner}:{branch}")));
        let closed = self.get(&path, "listing closed pull requests").await?;
        let is_unmerged = |pr: &&Value| pr["head"]["ref"] == branch && pr["merged_at"].is_null();
        Ok(items(&closed).iter().find(is_unmerged).cloned())
    }
}
