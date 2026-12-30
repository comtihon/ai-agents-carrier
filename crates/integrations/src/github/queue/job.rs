//! `github.merge_queue`: what carrier would merge next, repository by repository.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Object, Result, Value};
use chrono::{DateTime, TimeDelta, Utc};
use futures::{stream, FutureExt, StreamExt};

use super::{look, Decision, Rules, DEPENDABOT, HELD};
use crate::github::api::{Installation, Repo};
use crate::github::events::label_names;
use crate::github::policy::{GitHubPolicy, QueueMode, Queued, RuleAction};
use crate::github::pull_guard::is_by;
use crate::github::readiness::{checks, Check, Verdict};
use crate::github::router::{head_key, Router};
use crate::github::{approval, base};
use crate::shared::http::ApiResult;
use crate::shared::json::text;

/// Repositories looked at side by side.
const PARALLEL: usize = 4;
/// How long a build may take to show up at a new commit of the branch.
const APPEARS: TimeDelta = TimeDelta::minutes(10);

/// Looks at the open updates of every repository in the policy's `merge_queue`
/// and reports the next step of each. It has no way to take that step: `dry_run`
/// is the only mode besides `off`.
///
/// Nothing is stored. Each pass reads everything from GitHub, and stops at the
/// first pull request of a repository that can move.
pub struct MergeQueueJob {
    router: Arc<Router>,
}

/// A pull request as the list of open ones shows it.
struct Candidate {
    number: u64,
    /// 0 comes first.
    turn: u8,
}

/// The next step in a repository.
#[derive(Default)]
struct Next {
    /// `merge`, `update_branch`, `wait` or `nothing`.
    step: &'static str,
    number: Option<u64>,
    why: String,
    /// The others that were looked at, and what is said about them.
    others: Vec<Value>,
}

impl Next {
    fn nothing(why: impl Into<String>) -> Self {
        Self { step: "nothing", why: why.into(), ..Self::default() }
    }

    fn at(self, step: &'static str, number: u64, why: String) -> Self {
        Self { step, number: Some(number), why, ..self }
    }

    fn note(&mut self, number: u64, says: &str, why: impl Into<String>) {
        self.others.push(json!({"number": number, "says": says, "why": why.into()}));
    }
}

/// The open pull requests that may be the queue's business, in their order.
fn candidates(pulls: &[Value], base: &str, bot: &str) -> Vec<Candidate> {
    let candidate = |pr: &Value| {
        let labels = label_names(pr);
        let repairs = is_by(pr, bot) && text(&pr["head"]["ref"]).starts_with(base::BRANCH);
        let is_held = labels.iter().any(|label| HELD.contains(&label.as_str()));
        if pr["base"]["ref"] != *base || pr["draft"] != false || is_held || !(repairs || is_by(pr, DEPENDABOT)) {
            return None;
        }
        let approved = labels.iter().any(|label| label == approval::LABEL);
        let turn = if repairs { 0 } else { u8::from(!approved) + 1 };
        Some(Candidate { number: pr["number"].as_u64()?, turn })
    };
    let mut all: Vec<Candidate> = pulls.iter().filter_map(candidate).collect();
    all.sort_by_key(|candidate| (candidate.turn, candidate.number));
    all
}

/// What the builds of a branch say.
enum Branch {
    Settled,
    Running(String),
    Red(String),
}

/// Only what `app` reports counts, without the job in which GitHub looks for
/// updates: no commit repairs that one.
async fn branch(client: &Installation, repo: &Repo, tip: &str, app: &str, own_slug: &str) -> ApiResult<Branch> {
    let Some(found) = checks(client, repo, tip, own_slug).await? else {
        return Ok(Branch::Running("GitHub does not list all checks of the branch".into()));
    };
    let counts = |check: &&Check| check.app == app && !(app == "github-actions" && check.name == "Dependabot");
    let of = |verdict| found.iter().filter(counts).find(|check| check.verdict == verdict);
    if !found.iter().any(|check| counts(&check)) {
        // Not every repository builds the branch, or not after every change.
        let commit = client.commit(repo, tip).await?;
        let made = text(&commit["commit"]["committer"]["date"]).parse::<DateTime<Utc>>();
        let is_old = made.is_ok_and(|made| Utc::now() - made >= APPEARS);
        return Ok(if is_old { Branch::Settled } else { Branch::Running("the branch has no build yet".into()) });
    }
    Ok(match (of(Verdict::Red), of(Verdict::Pending)) {
        (Some(check), _) => Branch::Red(format!("check '{}' of the branch is red", check.name)),
        (None, Some(check)) => Branch::Running(format!("check '{}' of the branch is still running", check.name)),
        (None, None) => Branch::Settled,
    })
}

impl MergeQueueJob {
    /// The job on the same router as the webhook.
    pub fn new(router: Arc<Router>) -> Self {
        Self { router }
    }

    /// Whether a run of a routing rule works on the pull request.
    async fn is_worked_on(&self, policy: &GitHubPolicy, repo: &Repo, number: u64) -> Result<bool> {
        let prefix = head_key(repo.as_str(), number, "");
        for rule in policy.rules.iter().filter(|rule| rule.action == RuleAction::Workflow) {
            if self.router.runs.find_active_by_dedup_prefix(&rule.workflow_id, &prefix).await?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn next(&self, policy: &GitHubPolicy, queued: &Queued) -> Result<Next> {
        let repo = Repo::parse(&queued.repository)?;
        let client = self.router.github.client_for("", repo.as_str()).await?;
        let own_slug = self.router.github.app_slug().await?;
        let pulls = client.open_pulls(&repo).await?;
        let mut waiting = candidates(&pulls, &queued.base, &format!("{own_slug}[bot]"));
        if waiting.is_empty() {
            return Ok(Next::nothing("no open update"));
        }
        let tip = client.branch_sha(&repo, &queued.base).await?;
        match branch(&client, &repo, &tip, &queued.required_app, &own_slug).await? {
            Branch::Settled => {}
            Branch::Running(why) => return Ok(Next { step: "wait", why, ..Next::default() }),
            // Only its repair may go on.
            Branch::Red(why) => {
                waiting.retain(|candidate| candidate.turn == 0);
                if waiting.is_empty() {
                    return Ok(Next::nothing(why));
                }
            }
        }
        let required: Vec<&str> = queued.required_checks.iter().map(String::as_str).collect();
        let rules = Rules {
            base: &queued.base,
            required_checks: &required,
            required_app: &queued.required_app,
            own_slug: &own_slug,
            without_approval: queued.without_approval,
            approval_for: &policy.merge_queue.approval_for,
            person_for: &queued.person_for,
        };
        let mut next = Next::nothing("no open update is ready");
        for Candidate { number, .. } in waiting {
            // An update of its branch would start the same workflow once more.
            if self.is_worked_on(policy, &repo, number).await? {
                next.note(number, "leave", "a run works on it");
                continue;
            }
            match look(&client, &repo, number, &rules).await {
                Ok(Decision::Merge { head, why }) => {
                    let has_tip = client.compare(&repo, &tip, &head).await?.merge_base == tip;
                    return Ok(next.at(if has_tip { "merge" } else { "update_branch" }, number, why));
                }
                Ok(Decision::Wait(why)) => return Ok(next.at("wait", number, why)),
                Ok(Decision::AskAgain(why)) => next.note(number, "ask_again", why),
                Ok(Decision::Leave(why)) => next.note(number, "leave", why),
                // One that cannot be read must not stop the others.
                Err(error) => next.note(number, "error", error.to_string()),
            }
        }
        Ok(next)
    }

    async fn report(&self, policy: &GitHubPolicy, queued: &Queued) -> Value {
        let name = &queued.repository;
        match self.next(policy, queued).await {
            Ok(Next { step, number, why, others }) => {
                tracing::info!(repo = name, step, number, why, "github.merge_queue: dry run");
                json!({"repository": name, "step": step, "number": number, "why": why, "others": others})
            }
            Err(error) => {
                tracing::warn!(repo = name, %error, "github.merge_queue: repository skipped");
                json!({"repository": name, "step": "error", "why": error.to_string()})
            }
        }
    }
}

#[async_trait]
impl MaintenanceJob for MergeQueueJob {
    fn name(&self) -> &'static str {
        "github.merge_queue"
    }

    fn description(&self) -> &'static str {
        "Says which dependency update would be merged next in each repository; merges nothing"
    }

    async fn run(&self, _params: Object) -> Result<Value> {
        let policy = self.router.github.policy().await?;
        if policy.merge_queue.mode == QueueMode::Off {
            return Ok(json!({"mode": "off"}));
        }
        let mut reports = Vec::new();
        for queued in &policy.merge_queue.repositories {
            reports.push(self.report(&policy, queued).boxed());
        }
        let reports: Vec<Value> = stream::iter(reports).buffered(PARALLEL).collect().await;
        let count = |step: &str| reports.iter().filter(|report| report["step"] == *step).count();
        Ok(json!({"mode": "dry_run", "would_merge": count("merge"), "would_update": count("update_branch"),
            "waiting": count("wait"), "errors": count("error"), "repositories": reports}))
    }
}

#[cfg(test)]
#[path = "job_tests.rs"]
mod tests;
