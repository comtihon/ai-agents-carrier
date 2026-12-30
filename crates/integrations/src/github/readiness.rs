//! Whether a pull request can be merged, and what its checks say.

use std::collections::BTreeMap;

use carrier_core::{json, Value};
use chrono::{DateTime, Utc};

use super::api::{Installation, Repo};
use super::code_changes;
use super::events::GREEN_CONCLUSIONS;
use super::gate::all_statuses;
use super::policy::any_glob;
use super::pull_guard::{state_of, PullState};
use super::sync;
use crate::shared::http::ApiResult;
use crate::shared::json::{first_text, text};

/// What a step wants to know.
pub(super) struct Question<'a> {
    /// The only head that counts; the text may be empty when a template found
    /// nothing, and then no head does.
    pub expected_head: Option<&'a str>,
    /// The same for the base branch.
    pub expected_base: Option<&'a str>,
    /// Wait for the checks, too.
    pub wait_for_checks: bool,
    /// Public repositories where agents may use internal sources all the same.
    pub research_in: &'a [String],
    /// Carrier's App, whose own checks are never waited for.
    pub own_slug: &'a str,
}

/// What the step reports, but for `workflows_outdated` and `changes_code`: they
/// take more requests, which only the last look makes.
pub(super) struct Answer {
    value: Value,
    base: String,
}

impl Answer {
    /// Nothing is in the way of the merge.
    pub fn is_ready(&self) -> bool {
        self.value["mergeable"] == true && self.value["checks"]["state"] == "green"
    }

    /// Whether it is about this commit and base branch.
    pub fn is_about(&self, head: &str, base: &str) -> bool {
        self.base == base && text(&self.value["head_sha"]).eq_ignore_ascii_case(head)
    }

    pub async fn complete(mut self, client: &Installation, repo: &Repo, number: u64) -> Value {
        let head = text(&self.value["head_sha"]);
        let outdated = sync::workflows_outdated(client, repo, &self.base, &head).await.unwrap_or_else(|error| {
            tracing::warn!(repo = repo.as_str(), head, %error, "could not compare the workflow files");
            None
        });
        self.value["workflows_outdated"] = json!(outdated);
        let count = self.value["changed_files"].as_u64();
        let changes_code = code_changes::changes_code(client, repo, number, count).await.unwrap_or_else(|error| {
            tracing::warn!(repo = repo.as_str(), number, %error, "could not list the changed files");
            true
        });
        self.value["changes_code"] = changes_code.into();
        self.value
    }
}

pub(super) enum Look {
    Done(Answer),
    /// The pull request was closed or merged.
    Over(String),
    /// Not known yet; the answer to give when there is no time left.
    Wait(Answer),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    Green,
    Pending,
    Red,
}

pub(super) struct Check {
    /// Of the check run; 0 for a commit status.
    pub id: u64,
    pub name: String,
    /// `github-actions`, or empty for a commit status.
    pub app: String,
    pub verdict: Verdict,
    pub conclusion: String,
    pub completed_at: Option<DateTime<Utc>>,
    url: String,
}

/// Check runs and commit statuses of a commit, without those of `own_slug`.
/// `None` when GitHub lists only a part.
pub(super) async fn checks(
    client: &Installation,
    repo: &Repo,
    sha: &str,
    own_slug: &str,
) -> ApiResult<Option<Vec<Check>>> {
    let runs = client.check_runs(repo, sha).await?;
    let Some(statuses) = all_statuses(client, repo, sha).await? else { return Ok(None) };
    let time = |value: &Value| value.as_str().and_then(|at| at.parse().ok());
    let of_run = |run: &Value| {
        let conclusion = text(&run["conclusion"]);
        let verdict = match conclusion.as_str() {
            _ if run["status"] != "completed" => Verdict::Pending,
            conclusion if GREEN_CONCLUSIONS.contains(&conclusion) => Verdict::Green,
            _ => Verdict::Red,
        };
        let url = first_text([&run["html_url"], &run["details_url"]]);
        Check {
            id: run["id"].as_u64().unwrap_or_default(),
            name: text(&run["name"]),
            app: text(&run["app"]["slug"]),
            verdict,
            conclusion,
            completed_at: time(&run["completed_at"]),
            url,
        }
    };
    let of_status = |status: &Value| {
        let state = text(&status["state"]).to_lowercase();
        let verdict = match state.as_str() {
            "success" => Verdict::Green,
            "pending" => Verdict::Pending,
            _ => Verdict::Red,
        };
        let (name, url) = (text(&status["context"]), text(&status["target_url"]));
        let completed_at = time(&status["updated_at"]);
        Check { id: 0, name, app: String::new(), verdict, conclusion: state, completed_at, url }
    };
    let own = |check: &Check| !check.app.is_empty() && check.app.eq_ignore_ascii_case(own_slug);
    let all = runs.iter().map(of_run).filter(|check| !own(check)).chain(statuses.iter().map(of_status));
    Ok(Some(all.collect()))
}

/// Names of the checks that failed on `sha`.
pub(super) async fn failing(client: &Installation, repo: &Repo, sha: &str, own_slug: &str) -> ApiResult<Vec<String>> {
    let all = checks(client, repo, sha, own_slug).await?.unwrap_or_default();
    Ok(all.into_iter().filter(|check| check.verdict == Verdict::Red).map(|check| check.name).collect())
}

/// The `checks` of the answer. Each failing one says whether it also fails on
/// the base branch: then the pull request did not break it.
async fn describe(
    client: &Installation,
    repo: &Repo,
    base: &str,
    own_slug: &str,
    head: Option<Vec<Check>>,
) -> ApiResult<Value> {
    let Some(head) = head else {
        return Ok(json!({"state": "unknown", "failing": [], "pending": [], "only_base_failures": false}));
    };
    let with = |verdict| head.iter().filter(move |check| check.verdict == verdict);
    let mut on_base = BTreeMap::new();
    if with(Verdict::Red).next().is_some() {
        let tip = client.branch_sha(repo, base).await?;
        for check in checks(client, repo, &tip, own_slug).await?.unwrap_or_default() {
            // Unknown while it still runs there.
            let fails = (check.verdict != Verdict::Pending).then_some(check.verdict == Verdict::Red);
            on_base.insert((check.app, check.name), fails);
        }
    }
    let fails_on_base = |check: &Check| on_base.get(&(check.app.clone(), check.name.clone())).copied().flatten();
    let failing: Vec<Value> = with(Verdict::Red)
        .map(|check| {
            json!({
                "name": check.name, "conclusion": check.conclusion, "url": check.url,
                "fails_on_base": fails_on_base(check),
            })
        })
        .collect();
    let pending: Vec<&str> = with(Verdict::Pending).map(|check| check.name.as_str()).collect();
    let state = match (failing.is_empty(), pending.is_empty()) {
        (false, _) => "red",
        (true, false) => "pending",
        (true, true) if head.is_empty() => "none",
        (true, true) => "green",
    };
    let only_base_failures = !failing.is_empty() && with(Verdict::Red).all(|check| fails_on_base(check) == Some(true));
    Ok(json!({"state": state, "failing": failing, "pending": pending, "only_base_failures": only_base_failures}))
}

/// Whether agents that work on the pull request may look into tickets and
/// internal documents: what they find can end up in a comment. Only when
/// nobody but members of the repository reads it, or an administrator allowed
/// it, and a person of the repository wrote the text that asks for it. A bot
/// passes on what strangers wrote, such as release notes.
fn may_use_internal_sources(pr: &Value, repo: &Repo, allowed: &[String]) -> bool {
    let author = text(&pr["user"]["login"]);
    let person = pr["user"]["type"] == "User" && !author.is_empty() && !author.to_lowercase().ends_with("[bot]");
    person && is_own_branch(pr) && (pr["base"]["repo"]["private"] == true || any_glob(allowed, repo.as_str()))
}

fn is_own_branch(pr: &Value) -> bool {
    let name = text(&pr["base"]["repo"]["full_name"]);
    !name.is_empty() && text(&pr["head"]["repo"]["full_name"]) == name
}

/// Which of the repositories an administrator `listed` agents that work on the
/// pull request may read. Bots count, too, since the list says what may be
/// read; but only where members alone see what comes of it, and only those of
/// the same owner.
pub(super) fn research_repositories<'a>(pr: &Value, repo: &Repo, listed: &'a [String]) -> Vec<&'a String> {
    if !is_own_branch(pr) || pr["base"]["repo"]["private"] != true {
        return Vec::new();
    }
    let owner = |name: &str| name.split('/').next().unwrap_or_default().to_lowercase();
    listed.iter().filter(|name| owner(name) == owner(repo.as_str())).collect()
}

/// Look at the pull request once.
pub(super) async fn look(client: &Installation, repo: &Repo, number: u64, question: &Question<'_>) -> ApiResult<Look> {
    let pr = client.pull(repo, number).await?;
    if let PullState::Over(reason) = state_of(&pr, repo, number) {
        return Ok(Look::Over(reason));
    }
    let head = text(&pr["head"]["sha"]);
    let state = text(&pr["mergeable_state"]);
    let found = checks(client, repo, &head, question.own_slug).await?;
    let unfinished =
        found.as_ref().is_none_or(|all| all.is_empty() || all.iter().any(|check| check.verdict == Verdict::Pending));
    let base = text(&pr["base"]["ref"]);
    let checks = describe(client, repo, &base, question.own_slug, found).await?;
    let internal_sources = may_use_internal_sources(&pr, repo, question.research_in);
    let answer = |mergeable: bool, state: &str, reason: Option<String>| {
        let value = json!({
            "mergeable": mergeable, "state": state, "head_sha": head, "base_branch": base, "reason": reason,
            "internal_sources": internal_sources, "changed_files": pr["changed_files"], "checks": checks,
        });
        Answer { value, base: base.clone() }
    };
    if let Some(expected) = question.expected_head.filter(|expected| !expected.eq_ignore_ascii_case(&head)) {
        let reason = if expected.is_empty() {
            "expected_head_sha is empty, so no head is the expected one".to_owned()
        } else {
            format!("the head is {head} now, not {expected}")
        };
        return Ok(Look::Done(answer(false, &state, Some(reason))));
    }
    if let Some(expected) = question.expected_base.filter(|expected| *expected != base) {
        let reason = format!("the base branch is '{base}' now, not '{expected}'");
        return Ok(Look::Done(answer(false, &state, Some(reason))));
    }
    match pr["mergeable"].as_bool() {
        None => {
            let reason = "GitHub has not found out whether the pull request can be merged";
            Ok(Look::Wait(answer(false, "unknown", Some(reason.into()))))
        }
        Some(false) => {
            let reason = "the pull request conflicts with its base branch";
            Ok(Look::Done(answer(false, &state, Some(reason.into()))))
        }
        Some(true) if question.wait_for_checks && unfinished => Ok(Look::Wait(answer(true, &state, None))),
        Some(true) => Ok(Look::Done(answer(true, &state, None))),
    }
}

#[cfg(test)]
#[path = "readiness_tests.rs"]
mod tests;
