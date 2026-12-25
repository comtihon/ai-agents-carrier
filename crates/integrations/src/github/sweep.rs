//! `github.wait_checks`: starts what a lost `check_run` delivery left behind.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};

use super::api::{Installation, Repo};
use super::conflict;
use super::events::{EventKind, GitHubEvent};
use super::gate::{self, Gate};
use super::merge;
use super::policy::{GitHubPolicy, Rule};
use super::router::{head_key, Outcome, Router};
use super::settings::GitHub;
use super::NAMESPACE;
use crate::shared::json::text;

const CURSOR: &str = "sweep:cursor";
/// Forgotten when the job has not run for this long.
const CURSOR_TTL: Duration = Duration::from_secs(24 * 3600);
const DEFAULT_BUDGET: u64 = 50;

/// Looks at open pull requests as if their last check had just finished, for
/// rules with `wait_for_all_checks`.
///
/// Parameter `max_gate_evaluations` (50) caps the pull requests examined on
/// GitHub per pass; the next pass goes on where this one stopped.
pub struct WaitChecksJob {
    router: Arc<Router>,
}

#[derive(Default)]
struct Counts {
    started: u64,
    existing: u64,
    pending: u64,
    unmatched: u64,
    errors: u64,
    evaluations: u64,
}

enum Swept {
    Started,
    Existing,
    Pending,
    Unmatched,
    Failed,
    /// No wait rule decides about this pull request.
    NotOurs,
    OutOfBudget,
}

/// An open pull request.
pub(super) struct Pull {
    pub client: Installation,
    pub repo: Repo,
    /// It, as the event its last check would have caused.
    pub event: GitHubEvent,
    pub updated_at: Option<DateTime<Utc>>,
}

/// The open pull requests of every connected repository, or of those in `only`
/// (names in lower case). What cannot be read is skipped.
pub(super) async fn open_pulls(github: &GitHub, job: &str, only: Option<&HashSet<String>>) -> Result<Vec<Pull>> {
    let wanted = |name: &&String| only.is_none_or(|only| only.contains(&name.to_lowercase()));
    let mut pulls = Vec::new();
    for installation in github.installations().await? {
        let id = installation.number();
        if installation.details.suspended || !installation.details.repositories.iter().any(|name| wanted(&name)) {
            continue;
        }
        let client = match github.client(id).await {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(installation = id, %error, "{job}: installation skipped");
                continue;
            }
        };
        for name in installation.details.repositories.iter().filter(wanted) {
            let Ok(repo) = Repo::parse(name) else { continue };
            match client.open_pulls(&repo).await {
                Ok(listed) => pulls.extend(listed.iter().filter_map(|pr| {
                    let event = as_event(&repo, id, pr)?;
                    let updated_at = text(&pr["updated_at"]).parse().ok();
                    Some(Pull { client: client.clone(), repo: repo.clone(), event, updated_at })
                })),
                Err(error) => tracing::warn!(repo = name, %error, "{job}: repository skipped"),
            }
        }
    }
    Ok(pulls)
}

impl WaitChecksJob {
    /// The job on the same router as the webhook.
    pub fn new(router: Arc<Router>) -> Self {
        Self { router }
    }

    async fn sweep(
        &self,
        pull: Pull,
        policy: &GitHubPolicy,
        rules: &[&Rule],
        counts: &mut Counts,
        budget: u64,
    ) -> Result<Swept> {
        let Pull { client, repo, mut event, .. } = pull;
        // Most pull requests of an organization concern no rule; they must not
        // use up the budget.
        if !rules.iter().any(|rule| rule.could_match(&event)) {
            return Ok(Swept::Unmatched);
        }
        let mut all_exist = true;
        for rule in rules {
            all_exist &= self.router.has_run(rule, &event).await?;
        }
        if all_exist {
            return Ok(Swept::Existing);
        }
        if counts.evaluations >= budget {
            return Ok(Swept::OutOfBudget);
        }
        if policy.needs_pull_request() {
            counts.evaluations += 1;
            merge::enrich(&client, &repo, &mut event, policy).await;
        }
        let mut swept = Swept::NotOurs;
        for rule in policy.matching(&event) {
            if !rule.is_wait_rule() {
                break;
            }
            if self.router.has_run(rule, &event).await? {
                return Ok(Swept::Existing);
            }
            if counts.evaluations >= budget {
                return Ok(Swept::OutOfBudget);
            }
            if rule.on_conflict && event.pr_conflicts {
                let head = head_key(repo.as_str(), event.pr_number.unwrap_or_default(), &event.sha);
                if conflict::was_started(&self.router, rule, &head).await? {
                    return Ok(Swept::Existing);
                }
                let started = matches!(self.router.start(rule, &event).await?, Outcome::Workflow { run: Ok(_), .. });
                return Ok(if started { Swept::Started } else { Swept::NotOurs });
            }
            counts.evaluations += 1;
            match gate::check(&client, rule, &self.router.own_slug().await, &repo, &event.sha).await {
                Gate::Open(runs) => {
                    let event = GitHubEvent { all_check_runs: Some(runs), ..event.clone() };
                    let started =
                        matches!(self.router.start(rule, &event).await?, Outcome::Workflow { run: Ok(_), .. });
                    return Ok(if started { Swept::Started } else { Swept::NotOurs });
                }
                Gate::OtherConclusion => swept = Swept::Pending,
                Gate::Closed(_) => return Ok(Swept::Pending),
                Gate::Failed(_) => return Ok(Swept::Failed),
            }
        }
        Ok(swept)
    }
}

/// A listed pull request as the event its last check would have caused.
fn as_event(repo: &Repo, installation: u64, pr: &Value) -> Option<GitHubEvent> {
    let mut event = GitHubEvent::new(EventKind::CheckRun, repo.as_str());
    event.action = "completed".into();
    event.installation_id = installation.to_string();
    event.set_pull_request(pr);
    event.branch = event.head_branch.clone();
    (event.pr_number.is_some() && !event.sha.is_empty()).then_some(event)
}

#[async_trait]
impl MaintenanceJob for WaitChecksJob {
    fn name(&self) -> &'static str {
        "github.wait_checks"
    }

    fn description(&self) -> &'static str {
        "Starts wait_for_all_checks rules for pull requests whose last check event was lost"
    }

    async fn run(&self, params: Object) -> Result<Value> {
        let budget = match params.get("max_gate_evaluations") {
            None | Some(Value::Null) => DEFAULT_BUDGET,
            Some(value) => text(value)
                .parse()
                .map_err(|_| Error::Invalid("github.wait_checks: max_gate_evaluations is not a number".into()))?,
        };
        let skipped = |why: &str| Ok(json!({"summary": why, "started": 0}));
        let policy = self.router.github.policy().await?;
        let rules: Vec<&Rule> = policy.rules.iter().filter(|r| r.is_wait_rule()).collect();
        if rules.is_empty() {
            return skipped("no enabled wait_for_all_checks rules");
        }
        if self.router.github.installations().await?.is_empty() {
            return skipped("no installations");
        }
        let mut pulls = open_pulls(&self.router.github, self.name(), None).await?;
        let store = &self.router.github.deps.claims;
        let total = pulls.len();
        let cursor = store.get(NAMESPACE, CURSOR).await?.and_then(|v| v.as_u64()).unwrap_or_default() as usize;
        let start = cursor.checked_rem(total).unwrap_or_default();
        pulls.rotate_left(start);

        let mut counts = Counts::default();
        let mut stopped_at = None;
        for (offset, pull) in pulls.into_iter().enumerate() {
            let name = format!("{}#{}", pull.event.repo, pull.event.pr_number.unwrap_or_default());
            // One pull request that fails must not stop the pass.
            let swept = self.sweep(pull, &policy, &rules, &mut counts, budget).await.unwrap_or_else(|error| {
                tracing::warn!(pull_request = name, %error, "github.wait_checks: pull request skipped");
                Swept::Failed
            });
            match swept {
                Swept::Started => counts.started += 1,
                Swept::Existing => counts.existing += 1,
                Swept::Pending => counts.pending += 1,
                Swept::Unmatched => counts.unmatched += 1,
                Swept::Failed => counts.errors += 1,
                Swept::NotOurs => {}
                Swept::OutOfBudget => {
                    stopped_at = Some((start + offset) % total);
                    break;
                }
            }
        }
        store.set(NAMESPACE, CURSOR, json!(stopped_at.unwrap_or_default()), Some(CURSOR_TTL)).await?;
        Ok(json!({
            "started": counts.started,
            "skipped_existing": counts.existing,
            "skipped_pending": counts.pending,
            "skipped_unmatched": counts.unmatched,
            "api_errors": counts.errors,
            "gate_calls": counts.evaluations,
            "rate_limited": stopped_at.is_some(),
        }))
    }
}

#[cfg(test)]
#[path = "sweep_tests.rs"]
mod tests;
