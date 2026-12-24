//! `github.reconcile`: another attempt for pull requests whose run failed.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Run, RunStatus};
use carrier_core::ports::{MaintenanceJob, RunFilter, StartRun};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};

use super::events::{EventKind, GitHubEvent};
use super::policy::{Dedupe, Rule};
use super::router::{attempt_key, head_key, trigger_pull, Router};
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
pub struct ReconcileJob {
    router: Arc<Router>,
}

impl ReconcileJob {
    /// The job on the same router as the webhook.
    pub fn new(router: Arc<Router>) -> Self {
        Self { router }
    }

    /// Whether the pull request still is what the failed run worked on.
    async fn still_wanted(&self, rule: &Rule, key: &str, trigger: &Value) -> Result<bool> {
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
        let same_head = head_key(repo.as_str(), number, &event.sha) == key;
        Ok(pr["state"] == "open" && same_head && rule.could_match(&event))
    }

    async fn restart(&self, rule: &Rule, failed: &Run, max_attempts: u64) -> Result<bool> {
        let Some(stored_key) = &failed.pr_head_dedup_key else { return Ok(false) };
        let key = stored_key.split(":retry").next().unwrap_or(stored_key);
        let runs = &self.router.runs;
        let pull = key.rsplit_once(':').map_or(key, |(pull, _)| pull);
        if runs.find_active_by_dedup_prefix(&rule.workflow_id, &format!("{pull}:")).await?.is_some() {
            return Ok(false);
        }
        // The summary has no state.
        let Some(run) = runs.get(&failed.id).await? else { return Ok(false) };
        let Some(trigger) = run.state.get("trigger_payload") else { return Ok(false) };
        if !self.still_wanted(rule, key, trigger).await? {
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
            let mut info = run.state.get("trigger_info").and_then(Value::as_object).cloned().unwrap_or_default();
            info.insert("retry_of".into(), json!(run.id));
            info.insert("attempt".into(), json!(attempt));
            info.insert("triggered_at".into(), json!(Utc::now().to_rfc3339()));
            let request = StartRun {
                workflow_id: rule.workflow_id.clone(),
                user_request: run.user_request.clone(),
                state: Object::from_iter([
                    ("trigger_payload".to_owned(), trigger.clone()),
                    ("trigger_info".to_owned(), info.into()),
                ]),
                pr_head_dedup_key: Some(retry_key),
                ..StartRun::default()
            };
            return match self.router.starter.start(request).await {
                Ok(id) => {
                    tracing::info!(failed = run.id, run = id, attempt, "github.reconcile: started another attempt");
                    Ok(true)
                }
                Err(error) => {
                    self.router.github.claims.release(&claim).await?;
                    if matches!(error, Error::Conflict(_)) {
                        Ok(false)
                    } else {
                        Err(error)
                    }
                }
            };
        }
        Ok(false)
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
        "Starts failed pull request runs again while the pull request still needs them"
    }

    async fn run(&self, params: Object) -> Result<Value> {
        let max_attempts = number(self.name(), &params, "max_attempts", 2)?;
        let min_age = number(self.name(), &params, "min_age_minutes", 10)?;
        let before = minutes_ago(min_age);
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
                match self.restart(rule, run, max_attempts).await {
                    Ok(true) => started += 1,
                    Ok(false) => {}
                    Err(error) => {
                        errors += 1;
                        tracing::warn!(run = run.id, %error, "github.reconcile: run skipped");
                    }
                }
            }
        }
        Ok(json!({"started": started, "examined": examined, "errors": errors}))
    }
}
