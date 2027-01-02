//! The end of a step, and starting a failed one again.

use carrier_core::{json, Object, Value};
use carrier_expr::python_str;

use super::{commits, Dag};
use crate::checks;
use crate::config::JobCategory;
use crate::outcome::{last_words, says_nothing};
use crate::proposal;
use crate::record::{
    AttemptReason, AttemptStatus, Decision, DecisionKind, DynamicRecord, DynamicStatus, Job, JobStatus,
};
use crate::text::clip;

fn summary_line(job: &Job) -> String {
    let summary = job.output().and_then(|o| o.get("summary")).map(python_str).unwrap_or_default();
    format!("- {} ({}, {}): {}", job.id, job.category, job.agent_id, clip(summary.trim(), 500))
}

impl Dag<'_> {
    /// Nothing runs and nothing will: decide how the step ended.
    pub fn conclude(&mut self) {
        if let Some(why) = &self.record.blocked_by_repository {
            self.record.summary = Some(format!("No change of this work can help: {why}"));
            self.record.status = DynamicStatus::Completed;
            return self.record.log("completed", None, "blocked by the repository");
        }
        if let Some(change) = &self.record.proposed_change {
            self.record.summary = Some(proposal::question(change));
            self.record.status = DynamicStatus::Completed;
            return self.record.log("completed", None, "a change was proposed");
        }
        if self.record.needs_human {
            self.record.status = DynamicStatus::NeedsHuman;
            return self.record.log("completed", None, "needs_human");
        }
        let gone = |id: &String| {
            self.record
                .job(id)
                .is_none_or(|j| matches!(j.status, JobStatus::Failed | JobStatus::Cancelled | JobStatus::Removed))
        };
        for id in self.ids(|j| j.status == JobStatus::Pending && j.depends_on.iter().any(gone)) {
            self.set_status(&id, JobStatus::Skipped);
            self.record.log("skipped", Some(&id), "a dependency failed or was removed");
        }
        let settled = |j: &&Job| matches!(j.status, JobStatus::Finished | JobStatus::Skipped);
        let unfinished: Vec<String> = self
            .record
            .active_jobs()
            .filter(|j| !settled(j))
            .map(|j| format!("{} ({})", j.id, j.status.name()))
            .collect();
        if !unfinished.is_empty() {
            return self.fail(format!("unfinished jobs: {}", unfinished.join(", ")));
        }
        let categories: Vec<_> = self.record.active_jobs().map(|j| j.category).collect();
        let missing = checks::minimums(&categories, &self.scope.config);
        if !missing.is_empty() {
            return self.fail(missing.join("; "));
        }
        let jobs: Vec<String> = self.record.active_jobs().map(summary_line).collect();
        let jobs = jobs.join("\n");
        self.record.summary = Some(match self.record.summary.take().filter(|s| !s.is_empty()) {
            Some(summary) => format!("{summary}\n\n{jobs}"),
            None => jobs,
        });
        self.record.status = DynamicStatus::Completed;
        self.record.log("completed", None, "");
    }
}

/// Whether routes may treat the work as good: the step completed, and the
/// validators passed what was pushed last, not something before it.
fn approved(record: &DynamicRecord) -> bool {
    let completed = record.status == DynamicStatus::Completed && !record.is_stuck();
    let current = match (commits::head(record), commits::validated(record)) {
        (None, _) => true,
        (Some(head), Some(validated)) => commits::same(&head, &validated),
        (Some(_), None) => false,
    };
    completed && current
}

impl DynamicRecord {
    /// Whether the step ended because its agents cannot go on, although it
    /// succeeded.
    pub fn is_stuck(&self) -> bool {
        self.needs_human || self.proposed_change.is_some() || self.blocked_by_repository.is_some()
    }

    /// What keeps them from it, if they said that.
    pub fn obstacle(&self) -> Option<String> {
        let question = match &self.proposed_change {
            Some(change) => Some(proposal::question(change)),
            None => self.needs_human_question.clone().filter(|_| self.needs_human),
        };
        let known = [question, self.blocked_by_repository.clone()];
        known.into_iter().flatten().find(|text| !says_nothing(text))
    }
}

/// What a person has to know when the workflow cannot go on after this step.
/// Never empty: also when nobody asked anything. It ends up in public comments,
/// so an error is only mentioned: it can have anything in it.
fn explanation(record: &DynamicRecord) -> String {
    if let Some(known) = record.obstacle() {
        return known;
    }
    let worked =
        record.jobs.iter().filter(|job| job.status != JobStatus::Removed && job.category != JobCategory::Planning);
    let results: Vec<String> = worked
        .map(|job| {
            let words = job.output().and_then(last_words).or_else(|| job.last_words());
            let words = words.unwrap_or_else(|| format!("{}, with nothing to read here", job.status.name()));
            format!("- {} ({}): {words}", job.id, job.category)
        })
        .collect();
    let what = match &record.error {
        Some(_) => "The work ended with an error, which the run in carrier shows.",
        None => "The agents asked nothing.",
    };
    if results.is_empty() {
        return format!("{what} There is no result.");
    }
    format!("{what} The last results of the jobs:\n\n{}", results.join("\n"))
}

/// What the step writes into the workflow's state, besides the tokens used.
pub(crate) fn result_of(record: &DynamicRecord) -> Object {
    let kept = record.jobs.iter().filter(|j| j.status != JobStatus::Removed);
    let jobs: Object = kept
        .map(|j| {
            let job = json!({
                "category": j.category, "agent_id": j.agent_id, "status": j.status, "output": j.output(),
            });
            (j.id.clone(), job)
        })
        .collect();
    let mut result = Object::from_iter([
        ("status".to_owned(), json!(record.status)),
        ("summary".to_owned(), json!(record.summary)),
        ("error".to_owned(), json!(record.error)),
        ("jobs".to_owned(), jobs.into()),
        ("approved".to_owned(), approved(record).into()),
        ("validated_head_sha".to_owned(), json!(commits::validated(record))),
        ("blocked_by_repository".to_owned(), json!(record.blocked_by_repository)),
        ("proposed_change".to_owned(), json!(record.proposed_change)),
        ("budget_exceeded".to_owned(), record.budget_exceeded.into()),
        ("explanation".to_owned(), explanation(record).into()),
    ]);
    if let Some(change) = &record.proposed_change {
        // For workflows that do not route on the change itself.
        result.insert("needs_human".into(), true.into());
        result.insert("needs_human_question".into(), proposal::question(change).into());
    }
    if record.needs_human {
        result.insert("needs_human".into(), true.into());
        result.insert("needs_human_question".into(), json!(record.needs_human_question.as_deref().unwrap_or_default()));
        if let Some(solution) = &record.needs_human_solution {
            result.insert("needs_human_solution".into(), solution.clone());
        }
    }
    result
}

/// The state keys of `output_mapping` (`{result key: state key}`).
/// `needs_human` always has a value, as `approved` does, so that routes can
/// read them however the step ended.
pub(crate) fn lifted_outputs(mapping: &[(String, String)], result: &Object) -> Object {
    let value = |key: &str| match (result.get(key), key) {
        (Some(value), _) => value.clone(),
        (None, "needs_human") => false.into(),
        (None, "needs_human_question") => "".into(),
        (None, _) => Value::Null,
    };
    mapping.iter().map(|(from, to)| (to.clone(), value(from))).collect()
}

/// Make the record of a step that did not succeed runnable again: finished
/// work stays, everything else runs again with one more retry granted.
///
/// Returns the job runs that must not go on.
pub(crate) fn reset_for_retry(record: &mut DynamicRecord) -> Vec<String> {
    for decision in record.decisions.iter_mut().filter(|d| !d.resolved) {
        decision.resolve(false, Some("superseded by a manual retry".into()));
    }
    let mut stopped = Vec::new();
    for job in &mut record.jobs {
        if matches!(job.status, JobStatus::Finished | JobStatus::Pending | JobStatus::Removed) {
            continue;
        }
        if let Some(last) = job.attempts.last_mut().filter(|a| a.status == AttemptStatus::Running) {
            last.status = AttemptStatus::Cancelled;
            stopped.extend(last.child_run_id.clone());
        }
        job.status = JobStatus::Pending;
        job.awaiting.clear();
        job.pending_reason = Some(AttemptReason::Retry);
        (job.resume_at, job.limit_since, job.limit_waits) = (None, None, 0);
        // The form in which the retry budget counts what a person granted.
        let payload = Object::from_iter([("job_id".to_owned(), json!(job.id))]);
        let mut granted = Decision::new(DecisionKind::Escalation, &format!("manual retry of {}", job.id), payload);
        granted.resolve(true, Some("manual retry".into()));
        record.decisions.push(granted);
    }
    // Their jobs run again, which settles these.
    record.situations.retain(|s| !s.kind.blocks());
    record.limited.clear();
    record.review_rounds.clear();
    record.rejections.clear();
    record.job_head_sha.clear();
    record.validator_last_sha.clear();
    (record.needs_human, record.needs_human_question) = (false, None);
    (record.budget_exceeded, record.blocked_by_repository, record.proposed_change) = (false, None, None);
    record.meta_answered();
    (record.finished, record.error) = (false, None);
    record.status = if record.jobs.is_empty() { DynamicStatus::Planning } else { DynamicStatus::Running };
    record.log("manual_retry", None, "");
    stopped
}
