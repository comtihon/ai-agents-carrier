//! What is known about a base branch at its tip.

use std::time::Duration;

use chrono::{DateTime, Utc};

use super::notes::Name;
use crate::github::api::{Installation, Repo};
use crate::github::readiness::{checks, Check, Verdict};
use crate::shared::http::ApiResult;

/// How long the result of a check stands for its branch: tools it installs
/// change without a commit. Nothing runs again more often than this.
pub(super) const FRESH: Duration = Duration::from_secs(6 * 3600);

pub(super) struct Tip {
    pub sha: String,
    checks: Vec<Check>,
}

/// What the base branch says about a check.
pub(super) enum OnBase<'a> {
    Red,
    Green,
    Running,
    /// `check` is too old to say anything.
    Old {
        check: &'a Check,
        /// Every result of that name was red, old or not.
        is_red: bool,
    },
    /// Several checks have this name and do not agree.
    Mixed,
    /// It never ran there.
    Missing,
}

pub(super) fn is_within(at: DateTime<Utc>, time: Duration) -> bool {
    (Utc::now() - at).to_std().unwrap_or_default() < time
}

impl Tip {
    pub async fn of(client: &Installation, repo: &Repo, base: &str, own_slug: &str) -> ApiResult<Self> {
        let sha = client.branch_sha(repo, base).await?;
        let checks = checks(client, repo, &sha, own_slug).await?.unwrap_or_default();
        Ok(Self { sha, checks })
    }

    /// All results of `name`; jobs of two workflows can have the same one. A
    /// job that was skipped says nothing about the branch.
    fn results<'a, 'b>(&'a self, name: &'b Name) -> impl Iterator<Item = &'a Check> + use<'a, 'b> {
        self.checks.iter().filter(|check| name.is_of(check) && check.conclusion != "skipped")
    }

    pub fn says(&self, name: &Name) -> OnBase<'_> {
        let found: Vec<&Check> = self.results(name).collect();
        let all = |verdict| found.iter().all(|check| check.verdict == verdict);
        let is_old = |check: &&&Check| !check.completed_at.is_some_and(|at| is_within(at, FRESH));
        if found.is_empty() {
            OnBase::Missing
        } else if found.iter().any(|check| check.verdict == Verdict::Pending) {
            OnBase::Running
        } else if let Some(check) = found.iter().find(is_old) {
            OnBase::Old { check, is_red: all(Verdict::Red) }
        } else if all(Verdict::Red) {
            OnBase::Red
        } else if all(Verdict::Green) {
            OnBase::Green
        } else {
            OnBase::Mixed
        }
    }

    /// Whether the branch passed all of `names` after `since`. What it said
    /// before is what everybody was misled by.
    pub fn passes_since(&self, names: &[Name], since: DateTime<Utc>) -> bool {
        let is_green =
            |check: &Check| check.verdict == Verdict::Green && check.completed_at.is_some_and(|at| at > since);
        let passes = |name: &Name| self.results(name).next().is_some() && self.results(name).all(is_green);
        !names.is_empty() && names.iter().all(passes)
    }

    pub fn red(&self) -> Vec<Name> {
        self.checks.iter().filter(|check| check.verdict == Verdict::Red).map(Name::from).collect()
    }
}
