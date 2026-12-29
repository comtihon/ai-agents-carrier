//! Another run for pull requests that got a conflict after theirs completed.
//!
//! Something else was merged first, the approved pull request can no longer be,
//! and GitHub reports that with no event. Part of `github.reconcile`, for rules
//! with `restart_on_conflict`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{json, Result, Value};
use chrono::{DateTime, Utc};

use super::events::GitHubEvent;
use super::policy::{GitHubPolicy, Rule};
use super::reconcile::{start_again, RECENT_RUNS, REMEMBER};
use super::router::{conflict_key, head_key, is_conflict_key, split_key, Router};
use super::stale::as_event_of;
use super::sweep::{open_pulls, Pull};
use super::NAMESPACE;

const CURSOR: &str = "conflicts:cursor";
/// Forgotten when the job has not run for this long.
const CURSOR_TTL: Duration = Duration::from_secs(24 * 3600);
/// What a new run is told as it is now, not as it was for the earlier one.
const REFRESHED: [&str; 7] = ["sha", "branch", "base_branch", "head_branch", "labels", "pr_title", "pr_draft"];

pub(super) struct Limits {
    /// Runs per head commit, whatever becomes of the base branch.
    pub restarts: u64,
    /// Pull requests read from GitHub per pass; the next pass goes on behind.
    pub checks: u64,
    /// The earlier run ended before.
    pub before: DateTime<Utc>,
}

#[derive(Default)]
pub(super) struct Counts {
    pub started: u64,
    pub checked: u64,
    pub errors: u64,
}

/// Whether a pull request's latest run leaves it to this job. A failed run is
/// started again as such, and of the cancelled ones only the router does not
/// repeat those for a conflict.
fn is_over(run: &Run, key: &str) -> bool {
    run.status == RunStatus::Completed || (run.status == RunStatus::Cancelled && is_conflict_key(key))
}

/// The latest run of each pull request (`{repo}:{pr}` in lower case) the rule's
/// workflow recently worked on, if it is over.
async fn finished(router: &Router, rule: &Rule, before: DateTime<Utc>) -> Result<HashMap<String, Run>> {
    let workflow_ids = Some(vec![rule.workflow_id.clone()]);
    let (runs, _) = router.runs.list(&RunFilter { workflow_ids, limit: RECENT_RUNS, ..RunFilter::default() }).await?;
    let mut latest: HashMap<String, Run> = HashMap::new();
    for run in runs {
        let Some((pull, _)) = run.pr_head_dedup_key.as_deref().and_then(split_key) else { continue };
        let pull = pull.to_lowercase();
        if latest.get(&pull).is_none_or(|other| other.created_at < run.created_at) {
            latest.insert(pull, run);
        }
    }
    latest.retain(|_, run| run.updated_at <= before && is_over(run, run.pr_head_dedup_key.as_deref().unwrap_or("")));
    Ok(latest)
}

fn claim_key(rule: &Rule, head: &str, restart: u64) -> String {
    format!("conflict:{}:{head}:{restart}", rule.workflow_id)
}

/// Whether this job has started the rule's workflow for a conflict of the head
/// `head` names. Then the head is its business, and nobody starts another run
/// for the same conflict.
pub(super) async fn was_started(router: &Router, rule: &Rule, head: &str) -> Result<bool> {
    let head = router.current(&rule.workflow_id, head).await?;
    router.github.claims.is_held(&claim_key(rule, &head, 1)).await
}

/// Start the workflow again if GitHub says that the pull request conflicts.
async fn restart_one(
    router: &Router,
    policy: &GitHubPolicy,
    (rule, earlier, pull): (&Rule, &Run, &Pull),
    restarts: u64,
) -> Result<bool> {
    let Pull { client, repo, event, .. } = pull;
    let Some(number) = event.pr_number else { return Ok(false) };
    let pr = client.pull(repo, number).await?;
    // `null`: GitHub has not worked it out; the next pass asks again.
    let mut event = as_event_of(rule, event);
    event.set_pull_request(&pr);
    event.branch = event.head_branch.clone();
    if event.pr_state != "open" || !event.pr_conflicts || event.sha.is_empty() || !policy.could_restart(rule, &event) {
        return Ok(false);
    }
    // The summary has no state.
    let Some(run) = router.runs.get(&earlier.id).await? else { return Ok(false) };
    let Some(trigger) = run.state.get("trigger_payload") else { return Ok(false) };
    // Another rule may share the workflow, with filters only an event answers.
    if run.state.get("trigger_info").is_none_or(|info| info["rule"] != rule.name.as_str()) {
        return Ok(false);
    }
    let base = client.branch_sha(repo, &event.base_branch).await?;
    if base.is_empty() {
        return Ok(false);
    }
    let prefix = head_key(repo.as_str(), number, "");
    if router.runs.find_active_by_dedup_prefix(&rule.workflow_id, &prefix).await?.is_some() {
        return Ok(false);
    }
    let head = router.current(&rule.workflow_id, &head_key(repo.as_str(), number, &event.sha)).await?;
    let Some(key) = router.free_key(&rule.workflow_id, &conflict_key(&head, &base)).await? else { return Ok(false) };
    for restart in 1..=restarts {
        // Counts also when the run is deleted or the base branch moves on.
        let claim = claim_key(rule, &head, restart);
        if router.github.claims.claim(&claim, REMEMBER).await? {
            let why = ("conflict_with", json!(base));
            return start_again(router, &run, refreshed(trigger, &event), why, key, &claim).await;
        }
    }
    tracing::warn!(repo = repo.as_str(), number, "github.reconcile: conflicts again and again, left alone");
    Ok(false)
}

/// The earlier run's event with what may have changed since.
pub(super) fn refreshed(trigger: &Value, event: &GitHubEvent) -> Value {
    let mut trigger = trigger.as_object().cloned().unwrap_or_default();
    if trigger.get("sha").and_then(Value::as_str) != Some(&event.sha) {
        trigger.remove("all_check_runs");
    }
    let now = event.to_object();
    trigger.extend(REFRESHED.iter().filter_map(|key| Some(((*key).to_owned(), now.get(*key)?.clone()))));
    trigger.into()
}

/// One pass over the rules with `restart_on_conflict`.
pub(super) async fn restart(router: &Router, policy: &GitHubPolicy, limits: &Limits, job: &str) -> Result<Counts> {
    let mut counts = Counts::default();
    let mut work = Vec::new();
    for rule in policy.rules.iter().filter(|rule| rule.enabled && rule.restart_on_conflict) {
        work.push((rule, finished(router, rule, limits.before).await?));
    }
    let pulls_with_runs = work.iter().flat_map(|(_, runs)| runs.keys());
    let repos: HashSet<String> = pulls_with_runs.filter_map(|pull| Some(pull.rsplit_once(':')?.0.to_owned())).collect();
    if repos.is_empty() {
        return Ok(counts);
    }
    // The list does not say what conflicts, but it spares asking about each
    // pull request that was merged long ago.
    let pulls = open_pulls(&router.github, job, Some(&repos)).await?;
    let mut candidates = Vec::new();
    for (rule, runs) in &work {
        for pull in &pulls {
            let name = head_key(pull.repo.as_str(), pull.event.pr_number.unwrap_or_default(), "").to_lowercase();
            let Some(run) = runs.get(name.trim_end_matches(':')) else { continue };
            let supposed = GitHubEvent { pr_conflicts: true, ..as_event_of(rule, &pull.event) };
            if policy.could_restart(rule, &supposed) {
                candidates.push((*rule, run, pull));
            }
        }
    }
    let total = candidates.len();
    if total == 0 {
        return Ok(counts);
    }
    let store = &router.github.deps.claims;
    let cursor = store.get(NAMESPACE, CURSOR).await?.and_then(|v| v.as_u64()).unwrap_or_default() as usize;
    let start = cursor % total;
    candidates.rotate_left(start);
    let budget = usize::try_from(limits.checks).unwrap_or(usize::MAX).min(total);
    for (rule, run, pull) in candidates.into_iter().take(budget) {
        counts.checked += 1;
        match restart_one(router, policy, (rule, run, pull), limits.restarts).await {
            Ok(started) => counts.started += u64::from(started),
            Err(error) => {
                counts.errors += 1;
                tracing::warn!(run = run.id, %error, "github.reconcile: pull request skipped");
            }
        }
    }
    let next = if budget == total { 0 } else { (start + budget) % total };
    store.set(NAMESPACE, CURSOR, json!(next), Some(CURSOR_TTL)).await?;
    Ok(counts)
}

#[cfg(test)]
#[path = "conflict_tests.rs"]
mod tests;
