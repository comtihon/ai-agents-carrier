//! Which runs are cleaned.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use carrier_core::model::{Run, RunOutcome, RunStatus};
use carrier_core::ports::{Repository, RunFilter};
use carrier_core::{json, Error, Object, Result};
use carrier_steps::approvals::{ApprovalCase, CaseStatus};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;

use super::records::Kind;
use super::settings::{Combine, RunRule};
use super::Autoclean;

/// Runs read in one go.
const PAGE: u32 = 500;
/// A run that just ended may still be told about, or be retried.
const SETTLING: TimeDelta = TimeDelta::hours(1);
const ENDED: [RunStatus; 4] = [RunStatus::Completed, RunStatus::Failed, RunStatus::Cancelled, RunStatus::Rejected];

/// Whether `rule` wants a run gone that has `newer` ended runs of its workflow
/// before it. Says nothing about whether it may go.
pub(super) fn is_wanted_gone(rule: &RunRule, run: &Run, newer: usize, now: DateTime<Utc>) -> bool {
    let beyond = rule.keep_latest.map(|keep| newer >= keep as usize);
    // The newest are safe from every other condition too.
    if !rule.enabled || beyond == Some(false) {
        return false;
    }
    let outcome = run.outcome();
    let successful = matches!(outcome, Some(RunOutcome::Succeeded | RunOutcome::CompletedWithErrors));
    let conditions = [
        beyond,
        rule.successful.then_some(successful),
        rule.failed.then_some(outcome == Some(RunOutcome::Failed)),
        rule.older_than.map(|age| run.updated_at < age.before(now)),
    ];
    let mut set = conditions.into_iter().flatten().peekable();
    match rule.combine {
        Combine::And => set.peek().is_some() && set.all(|holds| holds),
        Combine::Or => set.any(|holds| holds),
    }
}

/// What says that a run is still needed.
struct Needed {
    /// Runs that have not ended.
    unfinished: HashSet<String>,
    /// Runs that started one of them.
    parents: HashSet<String>,
    /// With a decision somebody has to make.
    undecided: HashSet<String>,
    pinned: BTreeSet<String>,
    now: DateTime<Utc>,
}

impl Needed {
    /// `parent_of`: of ended runs.
    fn keeps(&self, run: &Run, parent_of: &HashMap<String, String>) -> bool {
        if is_held(run, self.now) || self.undecided.contains(&run.id) || self.pinned.contains(&run.id) {
            return true;
        }
        if self.unfinished.contains(&run.id) || self.parents.contains(&run.id) {
            return true;
        }
        // The run at the top may still be going on.
        let (mut above, mut seen) = (run.parent_run_id.as_ref(), HashSet::new());
        while let Some(parent) = above.filter(|id| seen.insert(id.as_str())) {
            if self.unfinished.contains(parent) || self.undecided.contains(parent) {
                return true;
            }
            above = parent_of.get(parent);
        }
        false
    }
}

/// Not ended, only just ended, or in somebody's hands.
fn is_held(run: &Run, now: DateTime<Utc>) -> bool {
    !run.status.is_terminal()
        || run.updated_at > now - SETTLING
        || run.lease_expires_at.is_some_and(|expires| expires > now)
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct FoundRun {
    pub id: String,
    pub workflow_id: String,
    pub ended_at: DateTime<Utc>,
}

/// The runs of one workflow in a preview.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct OfWorkflow {
    pub workflow_id: String,
    pub name: String,
    pub count: usize,
    pub oldest: DateTime<Utc>,
    pub newest: DateTime<Utc>,
}

pub(super) fn by_workflow(runs: &[FoundRun], names: &BTreeMap<String, String>) -> Vec<OfWorkflow> {
    let mut found: BTreeMap<&str, OfWorkflow> = BTreeMap::new();
    for run in runs {
        let entry = found.entry(&run.workflow_id).or_insert_with(|| OfWorkflow {
            workflow_id: run.workflow_id.clone(),
            name: names.get(&run.workflow_id).unwrap_or(&run.workflow_id).clone(),
            count: 0,
            oldest: run.ended_at,
            newest: run.ended_at,
        });
        entry.count += 1;
        entry.oldest = entry.oldest.min(run.ended_at);
        entry.newest = entry.newest.max(run.ended_at);
    }
    let mut found: Vec<_> = found.into_values().collect();
    found.sort_by_key(|entry| std::cmp::Reverse(entry.count));
    found
}

impl Autoclean {
    /// Every run that fits `filter`, without its heavy fields, newest first,
    /// and how many there are: a store leaves out what it cannot read.
    async fn all_runs(&self, filter: RunFilter) -> Result<(Vec<Run>, u64)> {
        let mut all: Vec<Run> = Vec::new();
        let mut seen = HashSet::new();
        let mut offset = 0;
        loop {
            let (page, total) = self.run_store.list(&RunFilter { offset, limit: PAGE, ..filter.clone() }).await?;
            // One that ended between two pages may be in both.
            all.extend(page.into_iter().filter(|run| seen.insert(run.id.clone())));
            offset += PAGE;
            if u64::from(offset) >= total {
                return Ok((all, total));
            }
        }
    }

    /// Runs that have not ended, jobs included. All of them, or an error.
    pub(super) async fn unfinished(&self) -> Result<Vec<Run>> {
        let statuses = RunStatus::INCOMPLETE.to_vec();
        let (runs, total) = self.all_runs(RunFilter { statuses, include_jobs: true, ..RunFilter::default() }).await?;
        if (runs.len() as u64) < total {
            let missing = "not every unfinished run could be read, so nothing is cleaned; the next pass tries again";
            return Err(Error::Unavailable(missing.into()));
        }
        Ok(runs)
    }

    async fn undecided(&self, run_id: Option<&str>) -> Result<HashSet<String>> {
        let cases: Arc<dyn Repository<ApprovalCase>> = self.store.repository();
        let found = match run_id {
            Some(id) => cases.find(Object::from_iter([("run_id".to_owned(), json!(id))])).await?,
            None => cases.list_all().await?,
        };
        let pending = found.into_iter().filter(|case| case.status == CaseStatus::Pending);
        Ok(pending.map(|case| case.run_id).collect())
    }

    pub(super) async fn runs(&self, rule: &RunRule, unfinished: &[Run], now: DateTime<Utc>) -> Result<Vec<FoundRun>> {
        if !rule.enabled {
            return Ok(Vec::new());
        }
        let ended = self.all_runs(RunFilter { statuses: ENDED.to_vec(), ..RunFilter::default() }).await?.0;
        let needed = Needed {
            unfinished: unfinished.iter().map(|run| run.id.clone()).collect(),
            parents: unfinished.iter().filter_map(|run| run.parent_run_id.clone()).collect(),
            undecided: self.undecided(None).await?,
            pinned: self.pinned(Kind::Run).await?,
            now,
        };
        let parents = ended.iter().filter_map(|run| Some((run.id.clone(), run.parent_run_id.clone()?)));
        let parent_of: HashMap<String, String> = parents.collect();
        let mut counted: HashMap<&str, usize> = HashMap::new();
        let mut found = Vec::new();
        for run in &ended {
            let newer = counted.entry(&run.graph_id).or_default();
            if is_wanted_gone(rule, run, *newer, now) && !needed.keeps(run, &parent_of) {
                let (id, workflow_id) = (run.id.clone(), run.graph_id.clone());
                found.push(FoundRun { id, workflow_id, ended_at: run.updated_at });
            }
            *newer += 1;
        }
        Ok(found)
    }

    /// Whether a run that was found may still go, asked right before it does.
    pub(super) async fn is_still_free(&self, found: &FoundRun) -> Result<bool> {
        let Some(run) = self.run_store.get(&found.id).await? else { return Ok(false) };
        if is_held(&run, (self.clock)()) || run.updated_at != found.ended_at {
            return Ok(false);
        }
        if self.pins.get(&Kind::Run.key(&run.id)).await?.is_some() || !self.undecided(Some(&run.id)).await?.is_empty() {
            return Ok(false);
        }
        let started = RunFilter {
            parent_run_id: Some(run.id.clone()),
            statuses: RunStatus::INCOMPLETE.to_vec(),
            include_jobs: true,
            limit: 1,
            ..RunFilter::default()
        };
        if !self.run_store.list(&started).await?.0.is_empty() {
            return Ok(false);
        }
        let (mut above, mut seen) = (run.parent_run_id, HashSet::new());
        while let Some(id) = above.filter(|id| seen.insert(id.clone())) {
            above = match self.run_store.get(&id).await? {
                Some(parent) if !parent.status.is_terminal() => return Ok(false),
                Some(parent) => parent.parent_run_id,
                None => None,
            };
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use carrier_core::model::StepStatus;
    use carrier_core::Value;

    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn run(status: RunStatus, days_ago: i64) -> Run {
        let at = now() - TimeDelta::days(days_ago);
        Run { status, created_at: at, updated_at: at, ..Run::new("r", "w", "") }
    }

    fn gone(rule: Value, run: &Run, newer: usize) -> bool {
        let rule: RunRule = serde_json::from_value(rule).unwrap();
        is_wanted_gone(&rule, run, newer, now())
    }

    #[test]
    fn the_newest_are_kept_whatever_else_holds() {
        let old = run(RunStatus::Completed, 400);
        for combine in ["and", "or"] {
            let rule = json!({"enabled": true, "combine": combine, "keep_latest": 5, "successful": true,
                              "older_than": {"value": 1, "unit": "days"}});
            for newer in 0..5 {
                assert!(!gone(rule.clone(), &old, newer), "{combine} {newer}");
            }
            assert!(gone(rule, &old, 5), "{combine}");
        }
    }

    #[test]
    fn and_needs_every_condition() {
        let rule = json!({"enabled": true, "failed": true, "older_than": {"value": 30, "unit": "days"}});
        assert!(gone(rule.clone(), &run(RunStatus::Failed, 31), 0));
        assert!(!gone(rule.clone(), &run(RunStatus::Failed, 29), 0));
        assert!(!gone(rule, &run(RunStatus::Completed, 31), 0));
        let few = json!({"enabled": true, "keep_latest": 1, "older_than": {"value": 48, "unit": "hours"}});
        assert!(gone(few.clone(), &run(RunStatus::Cancelled, 3), 1));
        assert!(!gone(few, &run(RunStatus::Cancelled, 1), 1));
    }

    #[test]
    fn or_needs_one() {
        let rule = json!({"enabled": true, "combine": "or", "failed": true,
                          "older_than": {"value": 30, "unit": "days"}});
        assert!(gone(rule.clone(), &run(RunStatus::Failed, 1), 0));
        assert!(gone(rule.clone(), &run(RunStatus::Completed, 31), 0));
        assert!(!gone(rule, &run(RunStatus::Completed, 1), 0));
    }

    #[test]
    fn outcomes_are_told_apart() {
        let only = |field: &str| json!({"enabled": true, field: true});
        let mut errors = run(RunStatus::Completed, 1);
        errors.step_statuses.insert("s".into(), StepStatus::Failed);
        // Its author chose to ignore that failure.
        assert!(gone(only("successful"), &errors, 0) && !gone(only("failed"), &errors, 0));
        for status in [RunStatus::Cancelled, RunStatus::Rejected] {
            assert!(!gone(only("failed"), &run(status, 1), 0) && !gone(only("successful"), &run(status, 1), 0));
        }
    }

    #[test]
    fn nothing_goes_without_a_condition_or_when_disabled() {
        let old = run(RunStatus::Completed, 400);
        for combine in ["and", "or"] {
            assert!(!gone(json!({"enabled": true, "combine": combine}), &old, 9));
        }
        assert!(!gone(json!({"enabled": false, "successful": true}), &old, 9));
    }

    #[test]
    fn a_run_in_use_is_held() {
        for status in RunStatus::INCOMPLETE {
            assert!(is_held(&run(status, 400), now()));
        }
        assert!(!is_held(&run(RunStatus::Failed, 1), now()));
        assert!(is_held(&run(RunStatus::Failed, 0), now()));
        let lease = Some(now() + TimeDelta::seconds(5));
        assert!(is_held(&Run { lease_expires_at: lease, ..run(RunStatus::Failed, 1) }, now()));
    }
}
