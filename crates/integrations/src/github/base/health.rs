//! `check_base`: whether the red checks of a pull request fail on its base
//! branch, too, asked again if the answer there is old.

use std::time::Duration;

use carrier_core::Value;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::actions::APP;
use super::notes::{key, Asked, Name, Notes, KEEP};
use super::BRANCH;
use crate::github::api::{Installation, Repo};
use crate::github::apps::Needs;
use crate::github::forks;
use crate::github::pull_guard::{state_of, PullState};
use crate::github::readiness::{checks, Check, Verdict};
use crate::github::settings::GitHub;
use crate::shared::http::{ApiError, ApiResult};
use crate::shared::json::text;

/// How long the result of a check stands for its branch: tools it installs
/// change without a commit. Nothing runs again more often than this.
const FRESH: Duration = Duration::from_secs(6 * 3600);
/// GitHub shows the old results for a moment after it was asked to run a
/// check again. After this time it did not do it.
const LAG: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::github) enum Status {
    /// Every red check fails on the base branch, too.
    Broken,
    /// One of them does not, so the pull request has to be repaired.
    Healthy,
    /// The checks of the pull request are not red any more or run again: they
    /// had failed by chance.
    Rerun,
    Unknown,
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
    pub number: u64,
    /// Carrier's App, whose own checks do not count.
    pub own_slug: &'a str,
}

/// A pull request's checks and those of its base branch.
pub(super) struct Case {
    pub pr: Value,
    pub head: String,
    pub base: String,
    pub tip: String,
    pub checks: Vec<Check>,
    on_base: Vec<Check>,
}

/// What the base branch says about a red check.
enum OnBase<'a> {
    Red,
    Green,
    Running,
    /// This is too old to say anything.
    Old(&'a Check),
    /// It never ran there.
    Missing,
}

/// What became of the wish to run a check again.
enum Request {
    Asked,
    /// Carrier must not or cannot.
    Refused(String),
}

fn is_within(at: DateTime<Utc>, time: Duration) -> bool {
    (Utc::now() - at).to_std().unwrap_or_default() < time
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

    fn on_base(&self, check: &Check) -> OnBase<'_> {
        let name = Name::from(check);
        let Some(there) = self.on_base.iter().find(|other| name.is_of(other)) else { return OnBase::Missing };
        match there.verdict {
            Verdict::Pending => OnBase::Running,
            _ if !there.completed_at.is_some_and(|at| is_within(at, FRESH)) => OnBase::Old(there),
            Verdict::Red => OnBase::Red,
            Verdict::Green => OnBase::Green,
        }
    }

    /// Whether the base branch passes every red check, as of now.
    pub fn is_base_green(&self) -> bool {
        self.red().all(|check| matches!(self.on_base(check), OnBase::Green))
    }

    pub fn is_base_fix(&self) -> bool {
        text(&self.pr["head"]["ref"]).starts_with(BRANCH)
    }

    pub fn is_fork_update(&self, repo: &Repo) -> bool {
        let head = &self.pr["head"];
        text(&head["ref"]).starts_with(forks::BRANCH)
            && text(&head["repo"]["full_name"]).eq_ignore_ascii_case(repo.as_str())
    }

    fn health(&self, status: Status, reason: impl Into<Option<String>>) -> Health {
        Health { status, base_branch: self.base.clone(), base_sha: self.tip.clone(), reason: reason.into() }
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
        let tip = client.branch_sha(repo, &base).await?;
        let on_base = checks(client, repo, &tip, own_slug).await?.unwrap_or_default();
        Ok(Ok(Case { pr, head, base, tip, checks: of_head, on_base }))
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
        let answers: Vec<(&Check, OnBase<'_>)> = case.red().map(|check| (check, case.on_base(check))).collect();
        if answers.is_empty() {
            return done(Status::Rerun, None);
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
            OnBase::Old(old) if old.verdict == Verdict::Green && old.app != APP => {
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
                OnBase::Old(old) => match self.ask_again(&case, old).await? {
                    Request::Asked => is_running = true,
                    // Red is the best that is known then.
                    Request::Refused(_) if old.verdict == Verdict::Red => {}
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
        self.github.writer(None, self.client, self.repo, &Needs::ACTIONS).await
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
        let asked = key("rerun", self.repo, &format!("{}:{run}", case.tip));
        if let Some(Asked { at }) = notes.read(&asked).await? {
            return Ok(if is_within(at, LAG) {
                Request::Asked
            } else {
                Request::Refused(format!("GitHub did not run {} on {} again", check.name, case.base))
            });
        }
        if let Some(why) = self.has_effects(&writer, case, run).await? {
            return Ok(Request::Refused(why));
        }
        if !notes.write_once(&asked, &Asked { at: Utc::now() }, FRESH).await? {
            return Ok(Request::Asked);
        }
        let red: Vec<Name> = case.on_base.iter().filter(|c| c.verdict == Verdict::Red).map(Name::from).collect();
        // The first one saw the results before any of them was run again.
        notes.write_once(&key("red", self.repo, &case.tip), &red, FRESH * 2).await?;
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

    /// Why the run on the base branch must not be repeated: a job that pull
    /// requests do not have may release or deploy something.
    async fn has_effects(&self, client: &Installation, case: &Case, run: u64) -> ApiResult<Option<String>> {
        let Some(jobs) = client.jobs(self.repo, run).await? else {
            return Ok(Some("the workflow has more jobs than GitHub lists".into()));
        };
        let runs_in_pull = |name: &str| {
            case.checks.iter().any(|check| check.app == APP && check.name == name && check.conclusion != "skipped")
        };
        let only_there = jobs.iter().find(|job| job["conclusion"] != "skipped" && !runs_in_pull(&text(&job["name"])));
        Ok(only_there.map(|job| {
            format!(
                "the workflow also runs {} on {}, which it does not for pull requests: it may deploy or release \
                 something, so carrier does not run it again",
                text(&job["name"]),
                case.base
            )
        }))
    }

    /// The base branch passes `checks`. If it did only when they ran again,
    /// they fail by chance: run those of the pull request again, once.
    async fn retry(&self, case: &Case, checks: &[&Check]) -> ApiResult<Request> {
        let notes = self.notes();
        let were_red: Vec<Name> = notes.read(&key("red", self.repo, &case.tip)).await?.unwrap_or_default();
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
