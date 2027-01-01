//! `github.reconcile`: another attempt for pull requests whose run failed, or
//! that got a conflict after it completed (see [`super::conflict`]), what runs
//! left to be done (see [`super::followups`]), and repairs of base branches (see
//! [`super::base`]).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::{MaintenanceJob, RunFilter, StartRun};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};

use super::base;
use super::conflict::{self, Limits};
use super::events::{EventKind, GitHubEvent};
use super::followups;
use super::policy::{Dedupe, GitHubPolicy, Rule};
use super::router::{attempt_key, head_key, split_key, trigger_pull, Router};
use crate::shared::json::text;

/// Attempts are counted this long; a head commit is rarely older.
pub(super) const REMEMBER: Duration = Duration::from_secs(30 * 24 * 3600);
const RECENT_RUNS: u32 = 100;

/// Starts the workflow of a `dedupe: pr_head` rule again when its run for the
/// current head of an open pull request failed.
///
/// The failed run's `on_finish` steps gave the pull request back (removed the
/// claim label); one that still matches the rule, labels included, may be
/// tried again. Parameters: `max_attempts` (2) per head commit, and
/// `min_age_minutes` (10) since the failure.
///
/// Rules with `restart_on_conflict` also get a run for a pull request that
/// conflicts with its base branch although its last run completed:
/// `max_conflict_restarts` (2) per head commit, one per commit of the base
/// branch, and `max_conflict_checks` (20) pull requests looked at per pass.
///
/// A push that arrived while a run worked on the pull request gets a run of
/// its own when that is over, and an approval that was held back for the checks
/// is given when they are green.
///
/// A run that waits for a person's answer about a pull request that is closed or
/// has a new commit is cancelled.
///
/// A pull request that repairs a broken base branch gets its run, and those that
/// waited for it another one when the branch works again. If one of these asks a
/// person because of the branch, that request is withdrawn first.
pub struct ReconcileJob {
    router: Arc<Router>,
}

impl ReconcileJob {
    /// The job on the same router as the webhook.
    pub fn new(router: Arc<Router>) -> Self {
        Self { router }
    }

    /// Whether the pull request still is what the failed run worked on.
    async fn still_wanted(&self, policy: &GitHubPolicy, rule: &Rule, head: &str, trigger: &Value) -> Result<bool> {
        let Some((repo, number, installation)) = trigger_pull(trigger) else { return Ok(false) };
        let client = self.router.github.client_for(&installation, repo.as_str()).await?;
        let pr = client.pull(&repo, number).await?;
        let mut event = GitHubEvent::new(EventKind::CheckRun, repo.as_str());
        if let Some(kind) = EventKind::parse(&text(&trigger["event"])) {
            event.event = kind;
        }
        event.action = text(&trigger["action"]);
        event.set_pull_request(&pr);
        event.branch = event.head_branch.clone();
        let same_head = head_key(repo.as_str(), number, &event.sha) == head;
        // A rule that hears of a new base branch starts a run for it.
        let retargeted = rule.hears("edited") && text(&trigger["base_branch"]) != event.base_branch;
        Ok(pr["state"] == "open" && same_head && !retargeted && policy.could_restart(rule, &event))
    }

    async fn restart(&self, policy: &GitHubPolicy, rule: &Rule, failed: &Run, max_attempts: u64) -> Result<bool> {
        let Some(stored_key) = &failed.pr_head_dedup_key else { return Ok(false) };
        let key = stored_key.split(":retry").next().unwrap_or(stored_key);
        let runs = &self.router.runs;
        let Some((pull, head)) = split_key(key) else { return Ok(false) };
        if runs.find_active_by_dedup_prefix(&rule.workflow_id, &format!("{pull}:")).await?.is_some() {
            return Ok(false);
        }
        // A person let the workflow begin again since; this run is history.
        if !key.starts_with(&self.router.current(&rule.workflow_id, head).await?) {
            return Ok(false);
        }
        // The summary has no state.
        let Some(run) = runs.get(&failed.id).await? else { return Ok(false) };
        let Some(trigger) = run.state.get("trigger_payload") else { return Ok(false) };
        if !self.still_wanted(policy, rule, head, trigger).await? {
            return Ok(false);
        }
        for attempt in 1..=max_attempts {
            let retry_key = attempt_key(key, attempt);
            match runs.find_by_dedup_key(&rule.workflow_id, &retry_key).await? {
                None => {}
                Some(run) if matches!(run.status, RunStatus::Failed | RunStatus::Cancelled) => continue,
                // A later attempt got through.
                Some(_) => return Ok(false),
            }
            // Counts also when the run is deleted later.
            let claim = format!("reconcile:{}:{retry_key}", rule.workflow_id);
            if !self.router.github.claims.claim(&claim, REMEMBER).await? {
                continue;
            }
            return start_again(&self.router, &run, trigger.clone(), ("attempt", json!(attempt)), retry_key, &claim)
                .await;
        }
        Ok(false)
    }
}

/// Start the workflow of `earlier` once more; `why` goes into `trigger_info`.
/// Gives `claim` back when no run was started.
pub(super) async fn start_again(
    router: &Router,
    earlier: &Run,
    trigger: Value,
    why: (&str, Value),
    key: String,
    claim: &str,
) -> Result<bool> {
    let mut info = earlier.state.get("trigger_info").and_then(Value::as_object).cloned().unwrap_or_default();
    info.insert("retry_of".into(), json!(earlier.id));
    info.insert(why.0.into(), why.1);
    info.insert("triggered_at".into(), json!(Utc::now().to_rfc3339()));
    let request = StartRun {
        workflow_id: earlier.graph_id.clone(),
        user_request: earlier.user_request.clone(),
        state: Object::from_iter([("trigger_payload".to_owned(), trigger), ("trigger_info".to_owned(), info.into())]),
        pr_head_dedup_key: Some(key.clone()),
        ..StartRun::default()
    };
    match router.starter.start(request).await {
        Ok(id) => {
            tracing::info!(earlier = earlier.id, run = id, key, "github.reconcile: started another run");
            Ok(true)
        }
        Err(error) => {
            router.github.claims.release(claim).await?;
            if matches!(error, Error::Conflict(_)) {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

pub(super) fn minutes_ago(minutes: u64) -> DateTime<Utc> {
    Utc::now() - chrono::Duration::minutes(i64::try_from(minutes).unwrap_or(i64::MAX / 100_000))
}

/// A numeric parameter of a job.
pub(super) fn number(job: &str, params: &Object, name: &str, default: u64) -> Result<u64> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => text(value).parse().map_err(|_| Error::Invalid(format!("{job}: {name} is not a number"))),
    }
}

#[async_trait]
impl MaintenanceJob for ReconcileJob {
    fn name(&self) -> &'static str {
        "github.reconcile"
    }

    fn description(&self) -> &'static str {
        "Starts runs for pull requests again after a failure, a conflict, a push during the run or a repair of the base \
         branch, and gives approvals that waited for the checks"
    }

    async fn run(&self, params: Object) -> Result<Value> {
        let max_attempts = number(self.name(), &params, "max_attempts", 2)?;
        let min_age = number(self.name(), &params, "min_age_minutes", 10)?;
        let before = minutes_ago(min_age);
        let limits = Limits {
            restarts: number(self.name(), &params, "max_conflict_restarts", 2)?,
            checks: number(self.name(), &params, "max_conflict_checks", 20)?,
            before,
        };
        let policy = self.router.github.policy().await?;
        let (mut started, mut examined, mut errors) = (0, 0, 0);
        for rule in policy.rules.iter().filter(|r| r.enabled && r.dedupe == Dedupe::PrHead) {
            let filter = RunFilter {
                workflow_ids: Some(vec![rule.workflow_id.clone()]),
                statuses: vec![RunStatus::Failed],
                limit: RECENT_RUNS,
                ..RunFilter::default()
            };
            let (failed, _) = self.router.runs.list(&filter).await?;
            for run in failed.iter().filter(|r| r.updated_at <= before && r.pr_head_dedup_key.is_some()) {
                examined += 1;
                match self.restart(&policy, rule, run, max_attempts).await {
                    Ok(true) => started += 1,
                    Ok(false) => {}
                    Err(error) => {
                        errors += 1;
                        tracing::warn!(run = run.id, %error, "github.reconcile: run skipped");
                    }
                }
            }
        }
        let withdrawn = self.router.drop_old_cards(&policy).await?;
        let conflicts = conflict::restart(&self.router, &policy, &limits, self.name()).await?;
        let left = followups::run(&self.router, &policy).await?;
        let bases = base::run(&self.router, &policy).await?;
        Ok(json!({
            "started": started,
            "examined": examined,
            "requests_withdrawn": withdrawn,
            "missed_started": left.started,
            "approved": left.approved,
            "conflicts_started": conflicts.started,
            "conflicts_checked": conflicts.checked,
            "base_repairs_started": bases.repairs,
            "base_waits_released": bases.released,
            "errors": errors + conflicts.errors + left.errors + bases.errors,
        }))
    }
}
