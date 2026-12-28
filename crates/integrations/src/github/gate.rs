//! Whether every check of a commit is done, for `wait_for_all_checks` rules.
//!
//! Fails closed: an API error or an incomplete listing never starts a run.

use carrier_core::Value;

use super::api::{Installation, Repo};
use super::policy::Rule;
use crate::shared::http::ApiResult;
use crate::shared::json::{items, text};

/// Pages of commit statuses read, 100 contexts each.
const MAX_STATUS_PAGES: usize = 10;

/// What the checks of a commit mean for a rule.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Gate {
    /// All done, and one of the rule's conclusions is among them.
    Open(Vec<Value>),
    /// All done, but the rule is about another kind of commit: the next
    /// matching rule decides.
    OtherConclusion,
    /// Not done yet.
    Closed(&'static str),
    /// GitHub could not say.
    Failed(&'static str),
}

impl Gate {
    /// Why nothing is started; `None` when it is open.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Open(_) => None,
            Self::OtherConclusion => Some("no matching conclusion"),
            Self::Closed(why) | Self::Failed(why) => Some(why),
        }
    }
}

/// Look at every check run and commit status of `sha`. Checks of `own_slug`,
/// carrier's App, are never waited for.
pub(super) async fn check(client: &Installation, rule: &Rule, own_slug: &str, repo: &Repo, sha: &str) -> Gate {
    let failed = |reason, error: &dyn std::fmt::Display| {
        tracing::warn!(rule = rule.name, repo = repo.as_str(), sha, %error, "{reason}; not starting");
        Gate::Failed(reason)
    };
    let runs = match client.check_runs(repo, sha).await {
        Ok(runs) => runs,
        Err(error) => return failed("api error listing checks", &error),
    };
    let statuses = match all_statuses(client, repo, sha).await {
        Ok(Some(statuses)) => statuses,
        Ok(None) => return failed("commit status incomplete", &"fewer statuses than announced"),
        Err(error) => return failed("api error reading commit status", &error),
    };
    judge(rule, own_slug, runs, &statuses)
}

fn judge(rule: &Rule, own_slug: &str, runs: Vec<Value>, statuses: &[Value]) -> Gate {
    let ignored = |run: &Value| {
        let slug = text(&run["app"]["slug"]).to_lowercase();
        let excluded = |other: &str| !slug.is_empty() && other.trim().to_lowercase() == slug;
        excluded(own_slug) || rule.wait_exclude_checks.iter().any(|s| excluded(s))
    };
    if runs.is_empty() && statuses.is_empty() {
        Gate::Closed("no checks reported")
    } else if runs.iter().any(|run| run["status"] != "completed" && !ignored(run)) {
        Gate::Closed("checks still in progress")
    } else if statuses.iter().any(|s| text(&s["state"]).eq_ignore_ascii_case("pending")) {
        // The aggregate `state` may say pending when every context is done.
        Gate::Closed("commit status pending")
    } else if rule.conclusions.is_empty() || runs.iter().any(|run| rule.allows_conclusion(&text(&run["conclusion"]))) {
        Gate::Open(runs)
    } else {
        Gate::OtherConclusion
    }
}

/// Every status context; `None` when GitHub lists fewer than it counts.
pub(super) async fn all_statuses(client: &Installation, repo: &Repo, sha: &str) -> ApiResult<Option<Vec<Value>>> {
    let first = client.status(repo, sha, 1).await?;
    let total = first["total_count"].as_u64().unwrap_or_default() as usize;
    let mut statuses = items(&first["statuses"]).to_vec();
    for page in 2..=MAX_STATUS_PAGES {
        if statuses.len() >= total {
            break;
        }
        let next = client.status(repo, sha, page).await?;
        if items(&next["statuses"]).is_empty() {
            break;
        }
        statuses.extend_from_slice(items(&next["statuses"]));
    }
    Ok((statuses.len() >= total).then_some(statuses))
}
