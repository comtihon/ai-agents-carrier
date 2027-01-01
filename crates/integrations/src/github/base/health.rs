//! `check_base`: whether the red checks of a pull request fail on its base
//! branch, too, asked again if the answer there is old.

use std::time::Duration;

use carrier_core::Value;
use chrono::Utc;
use serde::Serialize;

use super::actions::APP;
use super::effects;
use super::notes::{fix_key, key, Asked, End, Fix, Name, Notes, Wait, KEEP};
use super::tip::{is_within, OnBase, Tip, FRESH};
use super::BRANCH;
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::github::forks;
use crate::github::pull_guard::{state_of, PullState};
use crate::github::readiness::{checks, Check, Verdict};
use crate::github::settings::GitHub;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;

/// GitHub shows the old results for a moment after it was asked to run a
/// check again. After this time it did not do it.
pub(super) const LAG: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::github) enum Status {
    /// Every red check fails on the base branch, too.
    Broken,
    /// One of them does not, so the pull request has to be repaired.
    Healthy,
    /// The base branch moved on and is not known to be broken: the pull request
    /// needs what is new there first. At most once for each run.
    Outdated,
    /// The checks of the pull request are not red any more or run again: they
    /// had failed by chance.
    Rerun,
    Unknown,
    /// Of [`Patient::retry_early`]: every red check failed before a step of the
    /// project ran, and running them again did not help.
    Infrastructure,
    /// Of the same: a step of the project may have failed, or nothing did.
    Own,
}

#[derive(Debug, Clone, Serialize)]
pub(in crate::github) struct Health {
    pub status: Status,
    pub base_branch: String,
    pub base_sha: String,
    pub reason: Option<String>,
}

pub(in crate::github) enum Look {
    /// The pull request was closed or merged.
    Over(String),
    Done(Health),
    /// The checks still run; what to answer when there is no time left.
    Wait(Health),
}

/// The pull request that is looked at.
pub(in crate::github) struct Patient<'a> {
    pub github: &'a GitHub,
    pub client: &'a Installation,
    pub repo: &'a Repo,
    /// 0 when it is about a branch by itself.
    pub number: u64,
    /// Carrier's App, whose own checks do not count.
    pub own_slug: &'a str,
    pub run_id: &'a str,
    /// How often a person said in this run that it goes on.
    pub approvals: usize,
}

/// A pull request's checks and those of its base branch; or only the branch,
/// when it is about no pull request.
pub(super) struct Case {
    pub pr: Value,
    pub head: String,
    pub base: String,
    pub tip: Tip,
    pub checks: Vec<Check>,
    /// The repair of the base branch, if one is open.
    pub repair: Option<Fix>,
}

/// How a pull request with red checks stands to its base branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    /// Every red check fails there, or is being repaired.
    Broken,
    /// The pull request lacks commits of the base branch, which may be what its
    /// checks need.
    Outdated,
    /// It has everything, and the base branch passes all of them.
    Passes,
    Unsure,
}

/// What became of the wish to run a check again.
enum Request {
    Asked,
    /// Carrier must not or cannot.
    Refused(String),
}

/// A refusal is an answer; anything that may pass is an error.
fn refused(error: ApiError) -> ApiResult<Request> {
    if error.error.is_transient() {
        return Err(error);
    }
    Ok(Request::Refused(error.to_string()))
}

impl Case {
    pub fn red(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|check| check.verdict == Verdict::Red)
    }

    /// What the base branch says about each red check.
    fn answers(&self) -> Vec<(&Check, OnBase<'_>)> {
        let answer = |check| {
            let name = Name::from(check);
            // What the branch said before the repair was opened is what misled
            // everybody. A merge with a workflow's token starts no checks.
            let is_repaired = |fix: &Fix| {
                fix.checks.contains(&name) && !self.tip.passes_since(std::slice::from_ref(&name), fix.opened)
            };
            if self.repair.as_ref().is_some_and(is_repaired) {
                return (check, OnBase::Red);
            }
            (check, self.tip.says(&name))
        };
        self.red().map(answer).collect()
    }

    /// Whether it is about a branch by itself.
    pub fn is_branch(&self) -> bool {
        self.pr["number"].is_null()
    }

    pub fn is_base_fix(&self) -> bool {
        text(&self.pr["head"]["ref"]).starts_with(BRANCH)
    }

    pub fn is_fork_update(&self, repo: &Repo) -> bool {
        let head = &self.pr["head"];
        text(&head["ref"]).starts_with(forks::BRANCH)
            && text(&head["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
    }

    pub fn health(&self, status: Status, reason: impl Into<Option<String>>) -> Health {
        Health { status, base_branch: self.base.clone(), base_sha: self.tip.sha.clone(), reason: reason.into() }
    }
}

impl Patient<'_> {
    pub(super) fn notes(&self) -> Notes {
        self.github.base_notes()
    }

    /// The inner error says that the pull request is over.
    pub(super) async fn read(&self) -> ApiResult<Result<Case, String>> {
        let Self { client, repo, number, own_slug, .. } = *self;
        let pr = client.pull(repo, number).await?;
        if let PullState::Over(reason) = state_of(&pr, repo, number) {
            return Ok(Err(reason));
        }
        let (head, base) = (text(&pr["head"]["sha"]), text(&pr["base"]["ref"]));
        let of_head = checks(client, repo, &head, own_slug).await?.unwrap_or_default();
        let tip = Tip::of(client, repo, &base, own_slug).await?;
        let mut case = Case { pr, head, base, tip, checks: of_head, repair: None };
        // Neither of these ever waits for a repair.
        if !case.is_base_fix() && !case.is_fork_update(repo) {
            case.repair = self.open_repair(&case.base).await?;
        }
        Ok(Ok(case))
    }

    /// The repair of `base` that is open now, whatever `github.reconcile`
    /// noticed so far.
    async fn open_repair(&self, base: &str) -> ApiResult<Option<Fix>> {
        let known: Option<Fix> = self.notes().read(&fix_key(self.repo.as_str(), base)).await?;
        let Some(fix) = known.filter(|fix| fix.end.is_none()) else { return Ok(None) };
        let pr = self.client.pull(self.repo, fix.number).await?;
        Ok(End::of(&pr).is_none().then_some(fix))
    }

    /// What is known about the base branch, compared with what the pull request
    /// contains.
    pub(super) async fn standing(&self, case: &Case) -> ApiResult<Standing> {
        let answers = case.answers();
        let all = |is: fn(&OnBase<'_>) -> bool| answers.iter().all(|(_, there)| is(there));
        if all(|there| matches!(there, OnBase::Red)) {
            return Ok(Standing::Broken);
        }
        if self.client.compare(self.repo, &case.tip.sha, &case.head).await?.behind > 0 {
            return Ok(Standing::Outdated);
        }
        Ok(if all(|there| matches!(there, OnBase::Green)) { Standing::Passes } else { Standing::Unsure })
    }

    /// Whether this run may be sent back to bring the branch up to date. Once:
    /// a base branch that moves all the time must not keep it from the work.
    pub(super) async fn may_sync(&self, case: &Case) -> ApiResult<bool> {
        let (notes, key) = (self.notes(), key("synced", self.repo, &format!("{}:{}", self.number, self.run_id)));
        if notes.write_once(&key, &case.head, KEEP).await? {
            return Ok(true);
        }
        // The answer got lost, and nothing was done about it.
        Ok(notes.read::<String>(&key).await?.as_ref() == Some(&case.head))
    }

    /// The note that `case` waits for its base branch. `asked` when a person was
    /// asked meanwhile.
    pub(super) fn wait_for(&self, case: &Case, installation: &str, rule: &str, asked: bool) -> Wait {
        Wait {
            repo: self.repo.as_str().to_owned(),
            number: self.number,
            base: case.base.clone(),
            installation: installation.to_owned(),
            head: case.head.clone(),
            run_id: self.run_id.to_owned(),
            rule: rule.to_owned(),
            checks: case.red().map(Name::from).collect(),
            since: Utc::now(),
            tip: case.tip.sha.clone(),
            moved: None,
            kept: Utc::now(),
            asked,
        }
    }

    pub async fn look(&self) -> ApiResult<Look> {
        let case = match self.read().await? {
            Ok(case) => case,
            Err(over) => return Ok(Look::Over(over)),
        };
        let done = |status, reason: Option<String>| Ok(Look::Done(case.health(status, reason)));
        let wait = || {
            let reason = format!("the checks of {} did not finish in time", case.base);
            Ok(Look::Wait(case.health(Status::Unknown, reason)))
        };
        let answers = case.answers();
        if answers.is_empty() {
            return done(Status::Rerun, None);
        }
        match self.standing(&case).await? {
            Standing::Broken => return done(Status::Broken, None),
            Standing::Outdated if self.may_sync(&case).await? => {
                return done(Status::Outdated, Some(format!("the pull request lacks commits of {}", case.base)));
            }
            _ => {}
        }
        let green: Vec<&Check> =
            answers.iter().filter(|(_, there)| matches!(there, OnBase::Green)).map(|(check, _)| *check).collect();
        if !green.is_empty() {
            return match self.retry(&case, &green).await? {
                Request::Asked => wait(),
                Request::Refused(why) => done(Status::Healthy, Some(why)),
            };
        }
        // Nothing runs again when the answer would not depend on it.
        let hopeless = |check: &Check, there: &OnBase<'_>| match there {
            OnBase::Missing => Some(format!("{} never ran on {}", check.name, case.base)),
            OnBase::Mixed => {
                Some(format!("several checks of {} are called {} and do not agree", case.base, check.name))
            }
            OnBase::Old { check: old, is_red: false } if old.app != APP => {
                Some(format!("{} ran on {} long ago, and only GitHub Actions can run it again", old.name, case.base))
            }
            _ => None,
        };
        if let Some(why) = answers.iter().find_map(|(check, there)| hopeless(check, there)) {
            return done(Status::Unknown, Some(why));
        }
        let mut is_running = false;
        let mut unknown = None;
        for (_, there) in &answers {
            match there {
                OnBase::Running => is_running = true,
                OnBase::Old { check: old, is_red } => match self.ask_again(&case, old).await? {
                    Request::Asked => is_running = true,
                    // Red is the best that is known then.
                    Request::Refused(_) if *is_red => {}
                    Request::Refused(why) => unknown = Some(why),
                },
                _ => {}
            }
        }
        match unknown {
            Some(why) => done(Status::Unknown, Some(why)),
            None if is_running => wait(),
            None => done(Status::Broken, None),
        }
    }

    async fn writer(&self) -> ApiResult<Result<Installation, String>> {
        let writer = self.github.writer(None, self.client, self.repo, &Needs::ACTIONS).await?;
        Ok(writer.map_err(|why| why.to_string()))
    }

    /// Let GitHub run the workflow behind `check` of the base branch again,
    /// once for everybody who asks.
    async fn ask_again(&self, case: &Case, check: &Check) -> ApiResult<Request> {
        if check.app != APP {
            return Ok(Request::Refused(format!("{} is no job of GitHub Actions", check.name)));
        }
        let writer = match self.writer().await? {
            Ok(writer) => writer,
            Err(why) => return Ok(Request::Refused(why)),
        };
        let run = match writer.run_of_job(self.repo, check.id).await {
            Ok(run) => run,
            Err(error) => return refused(error),
        };
        let notes = self.notes();
        let asked = key("rerun", self.repo, &format!("{}:{run}", case.tip.sha));
        if let Some(Asked { at }) = notes.read(&asked).await? {
            return Ok(if is_within(at, LAG) {
                Request::Asked
            } else {
                Request::Refused(format!("GitHub did not run {} on {} again", check.name, case.base))
            });
        }
        match self.has_effects(&writer, case, run).await {
            Ok(None) => {}
            Ok(Some(why)) => return Ok(Request::Refused(why)),
            Err(error) => return refused(error),
        }
        if !notes.write_once(&asked, &Asked { at: Utc::now() }, FRESH).await? {
            return Ok(Request::Asked);
        }
        // The first one saw the results before any of them was run again.
        notes.write_once(&key("red", self.repo, &case.tip.sha), &case.tip.red(), FRESH * 2).await?;
        match writer.rerun(self.repo, run, false).await {
            Ok(()) => {
                let repo = self.repo.as_str();
                tracing::info!(repo, branch = case.base, run, "GitHub: running the checks of the base branch again");
                Ok(Request::Asked)
            }
            Err(error) => {
                notes.forget(&asked).await?;
                refused(error)
            }
        }
    }

    /// Why the run on the base branch must not be repeated: it may release or
    /// deploy something.
    async fn has_effects(&self, writer: &Installation, case: &Case, run: u64) -> ApiResult<Option<String>> {
        let Some(jobs) = writer.jobs(self.repo, run).await? else {
            return Ok(Some("the workflow has more jobs than GitHub lists".into()));
        };
        let runs_in_pull = |name: &str| {
            case.checks.iter().any(|check| check.app == APP && check.name == name && check.conclusion != "skipped")
        };
        let only_there = jobs.iter().find(|job| job["conclusion"] != "skipped" && !runs_in_pull(&text(&job["name"])));
        let why = match only_there {
            Some(job) => {
                let name = text(&job["name"]);
                Some(format!("the workflow also runs {name} on {}, which it does not for pull requests", case.base))
            }
            None => {
                let (path, name) = writer.workflow_of_run(self.repo, run).await?;
                let default = match text(&case.pr["base"]["repo"]["default_branch"]) {
                    branch if branch.is_empty() || branch == case.base => case.tip.sha.clone(),
                    branch => self.client.branch_sha(self.repo, &branch).await?,
                };
                effects::of_workflow(self.client, self.repo, (&path, &name), &case.tip.sha, &default).await?
            }
        };
        Ok(why.map(|why| format!("{why}: it may deploy or release something, so carrier does not run it again")))
    }

    /// The base branch passes `checks`. If it did only when they ran again,
    /// they fail by chance: run those of the pull request again, once.
    async fn retry(&self, case: &Case, checks: &[&Check]) -> ApiResult<Request> {
        let notes = self.notes();
        let were_red: Vec<Name> = notes.read(&key("red", self.repo, &case.tip.sha)).await?.unwrap_or_default();
        let by_chance = |check: &&&Check| check.app == APP && were_red.iter().any(|name| name.is_of(check));
        if checks.iter().filter(by_chance).count() < checks.len() {
            return Ok(Request::Refused(format!("{} passes them", case.base)));
        }
        let asked = key("again", self.repo, &format!("{}:{}", self.number, case.head));
        if let Some(Asked { at }) = notes.read(&asked).await? {
            let is_old = |check: &&Check| check.completed_at.is_none_or(|completed| completed < at);
            return Ok(if is_within(at, LAG) && checks.iter().any(is_old) {
                Request::Asked
            } else {
                Request::Refused("they failed again".into())
            });
        }
        let writer = match self.writer().await? {
            Ok(writer) => writer,
            Err(why) => return Ok(Request::Refused(why)),
        };
        let mut runs = std::collections::BTreeSet::new();
        for check in checks {
            match writer.run_of_job(self.repo, check.id).await {
                Ok(run) => runs.insert(run),
                Err(error) => return refused(error),
            };
        }
        if !notes.write_once(&asked, &Asked { at: Utc::now() }, KEEP).await? {
            return Ok(Request::Asked);
        }
        for run in runs {
            if let Err(error) = writer.rerun(self.repo, run, true).await {
                return refused(error);
            }
        }
        Ok(Request::Asked)
    }
}
