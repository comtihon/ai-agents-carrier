//! `github.release_claims`: takes back claims that no run holds any more.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::{MaintenanceJob, RunFilter};
use carrier_core::{json, Error, Object, Result, Value};

use super::events::GitHubEvent;
use super::policy::{Dedupe, GitHubPolicy, Rule, RuleAction};
use super::reconcile::{minutes_ago, number, REMEMBER};
use super::router::{head_key, trigger_pull, Router};
use super::sweep::{open_pulls, Pull};
use crate::shared::json::{string_list, text};

const DEFAULT_LABEL: &str = "carrier-fixing";
/// Labels that say what became of the work: the claim is not what keeps such a
/// pull request from being picked up.
const DECIDED: [&str; 2] = ["carrier-needs-human", "carrier-approved"];
/// More unfinished runs than this are not looked through.
const MAX_RUNS: u32 = 500;

/// Removes the label with which a workflow claims a pull request when no
/// unfinished run works on that pull request, so that the next event or
/// `github.wait_checks` picks it up again.
///
/// A run's `on_finish` steps normally do this; it takes a crash, a deleted run
/// or a workflow without such steps to leave a claim behind. Only pull requests
/// that an enabled `dedupe: pr_head` rule is about are looked at. Parameters:
/// `label` (`carrier-fixing`), `unless_labels`, `max_attempts` (2) per head
/// commit, and `min_age_minutes` (15) since the pull request last changed.
pub struct ReleaseClaimsJob {
    router: Arc<Router>,
}

/// Repository in lower case, and number.
type Subject = (String, u64);

struct Limits {
    label: String,
    unless: Vec<String>,
    max_attempts: u64,
    min_age: u64,
}

fn has_label(event: &GitHubEvent, label: &str) -> bool {
    event.labels.iter().any(|l| l.eq_ignore_ascii_case(label))
}

/// A listed pull request as the kind of event `rule` is about, for work that
/// outlived the event.
pub(super) fn as_event_of(rule: &Rule, event: &GitHubEvent) -> GitHubEvent {
    let mut event = event.clone();
    event.event = rule.events.first().copied().unwrap_or(event.event);
    event.action = rule.actions.first().cloned().unwrap_or(event.action);
    event
}

/// Whether `rule` would start its workflow for the pull request if it did not
/// carry `label`.
fn covers(rule: &Rule, event: &GitHubEvent, label: &str) -> bool {
    let mut event = as_event_of(rule, event);
    event.labels.retain(|l| !l.eq_ignore_ascii_case(label));
    rule.action == RuleAction::Workflow && rule.dedupe == Dedupe::PrHead && rule.could_match(&event)
}

impl ReleaseClaimsJob {
    /// The job on the same router as the webhook.
    pub fn new(router: Arc<Router>) -> Self {
        Self { router }
    }

    /// Every pull request an unfinished run of any workflow was started for.
    async fn worked_on(&self) -> Result<HashSet<Subject>> {
        let statuses = RunStatus::INCOMPLETE.to_vec();
        let filter = RunFilter { statuses, limit: MAX_RUNS, ..RunFilter::default() };
        let (runs, total) = self.router.runs.list(&filter).await?;
        if total > runs.len() as u64 {
            return Err(Error::Unavailable(format!("{total} unfinished runs are too many to look for claims")));
        }
        let mut subjects = HashSet::new();
        for summary in runs {
            // The summary has no state.
            let run: Option<Run> = self.router.runs.get(&summary.id).await?;
            let pull = run.as_ref().and_then(|run| trigger_pull(run.state.get("trigger_payload")?));
            subjects.extend(pull.map(|(repo, number, _)| (repo.as_str().to_lowercase(), number)));
        }
        Ok(subjects)
    }

    /// Whether the claim was removed.
    async fn release(&self, policy: &GitHubPolicy, pull: &Pull, limits: &Limits) -> Result<bool> {
        let Pull { client, repo, event, .. } = pull;
        let Some(number) = event.pr_number else { return Ok(false) };
        let claims = &self.router.github.claims;
        let Some(rule) = policy.rules.iter().find(|rule| covers(rule, event, &limits.label)) else { return Ok(false) };
        let head = self.router.current(&rule.workflow_id, &head_key(repo.as_str(), number, &event.sha)).await?;
        for attempt in 1..=limits.max_attempts {
            let key = format!("released:{head}:{attempt}");
            if !claims.claim(&key, REMEMBER).await? {
                continue;
            }
            // A run may have started since the runs were listed.
            let prefix = head_key(repo.as_str(), number, "");
            for rule in policy.rules.iter().filter(|rule| rule.action == RuleAction::Workflow) {
                if self.router.runs.find_active_by_dedup_prefix(&rule.workflow_id, &prefix).await?.is_some() {
                    claims.release(&key).await?;
                    return Ok(false);
                }
            }
            return match client.remove_label(repo, number, &limits.label).await {
                Ok(removed) => {
                    tracing::info!(repo = repo.as_str(), number, attempt, "github.release_claims: claim removed");
                    Ok(removed)
                }
                Err(error) => {
                    claims.release(&key).await?;
                    Err(error.into())
                }
            };
        }
        tracing::warn!(repo = repo.as_str(), number, "github.release_claims: claimed again and again, left alone");
        Ok(false)
    }
}

#[async_trait]
impl MaintenanceJob for ReleaseClaimsJob {
    fn name(&self) -> &'static str {
        "github.release_claims"
    }

    fn description(&self) -> &'static str {
        "Removes the claim label from pull requests no unfinished run works on"
    }

    async fn run(&self, params: Object) -> Result<Value> {
        let label = params.get("label").map(text).filter(|label| !label.is_empty());
        let unless = params.get("unless_labels").filter(|labels| !labels.is_null()).map(string_list);
        let limits = Limits {
            label: label.unwrap_or_else(|| DEFAULT_LABEL.into()),
            unless: unless.unwrap_or_else(|| DECIDED.map(str::to_owned).to_vec()),
            max_attempts: number(self.name(), &params, "max_attempts", 2)?,
            min_age: number(self.name(), &params, "min_age_minutes", 15)?,
        };
        let answer = |released: u64, claimed: usize, errors: u64| {
            Ok(json!({"released": released, "claimed": claimed, "errors": errors}))
        };
        let policy = self.router.github.policy().await?;
        if !policy.rules.iter().any(|rule| rule.enabled && rule.dedupe == Dedupe::PrHead) {
            return answer(0, 0, 0);
        }
        let mut pulls = open_pulls(&self.router.github, self.name(), None).await?;
        pulls.retain(|pull| {
            let event = &pull.event;
            has_label(event, &limits.label)
                && !limits.unless.iter().any(|label| has_label(event, label))
                && policy.rules.iter().any(|rule| covers(rule, event, &limits.label))
        });
        let claimed = pulls.len();
        // Without a time nobody knows how fresh the claim is.
        let before = minutes_ago(limits.min_age);
        pulls.retain(|pull| pull.updated_at.is_some_and(|updated| updated <= before));
        if pulls.is_empty() {
            return answer(0, claimed, 0);
        }
        // Asked after the pull requests: a run that was there then is seen.
        let worked_on = self.worked_on().await?;
        let (mut released, mut errors) = (0, 0);
        for pull in &pulls {
            let subject = (pull.repo.as_str().to_lowercase(), pull.event.pr_number.unwrap_or_default());
            if worked_on.contains(&subject) {
                continue;
            }
            match self.release(&policy, pull, &limits).await {
                Ok(true) => released += 1,
                Ok(false) => {}
                Err(error) => {
                    errors += 1;
                    tracing::warn!(repo = subject.0, number = subject.1, %error, "github.release_claims: skipped");
                }
            }
        }
        answer(released, claimed, errors)
    }
}

#[cfg(test)]
#[path = "stale_tests.rs"]
mod tests;
