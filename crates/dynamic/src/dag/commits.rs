//! Which commit the validators passed.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};

use crate::config::JobCategory;
use crate::outcome::{text_of, verdict_of, Verdict};
use crate::record::{AttemptStatus, DynamicRecord, Job, JobAttempt};

struct Push<'r> {
    job: &'r Job,
    at: DateTime<Utc>,
    sha: String,
}

/// Every commit a job said it pushed. Also those of failed attempts and of
/// jobs that were removed: they are in the repository all the same.
fn pushes(record: &DynamicRecord) -> impl Iterator<Item = Push<'_>> {
    let pushing = |job: &&Job| matches!(job.category, JobCategory::Execution | JobCategory::Integration);
    record.jobs.iter().filter(pushing).flat_map(|job| {
        job.attempts.iter().filter_map(move |attempt| {
            let sha = text_of(attempt.output.as_ref(), "head_sha")?;
            Some(Push { job, at: attempt.finished_at?, sha })
        })
    })
}

/// The commit pushed last.
pub(super) fn head(record: &DynamicRecord) -> Option<String> {
    pushes(record).max_by_key(|push| push.at).map(|push| push.sha)
}

/// The commit the latest validation passed: the last one the jobs before it
/// had pushed when it started. `None` when it passed none, or nothing.
pub(super) fn validated(record: &DynamicRecord) -> Option<String> {
    let validations = record.active_jobs().filter(|job| job.category == JobCategory::Validation);
    let judged = validations.flat_map(|job| job.attempts.iter().map(move |attempt| (job, attempt)));
    // Without a verdict it still ended after the older ones, and passed nothing.
    let judged =
        judged.filter(|(_, a)| a.status == AttemptStatus::Finished || verdict_of(a.output.as_ref()) != Verdict::None);
    let (job, attempt): (&Job, &JobAttempt) = judged.max_by_key(|(_, a)| a.finished_at)?;
    if attempt.status != AttemptStatus::Finished || verdict_of(attempt.output.as_ref()) != Verdict::Pass {
        return None;
    }
    let seen = pushes(record).filter(|p| p.at <= attempt.started_at && builds_on(record, job, &p.job.id));
    seen.max_by_key(|push| push.at).map(|push| push.sha)
}

/// Whether `job` depends on `earlier`, directly or not.
fn builds_on(record: &DynamicRecord, job: &Job, earlier: &str) -> bool {
    let (mut seen, mut open) = (BTreeSet::new(), vec![job]);
    while let Some(job) = open.pop() {
        for dep in &job.depends_on {
            if dep == earlier {
                return true;
            }
            if seen.insert(dep.as_str()) {
                open.extend(record.job(dep));
            }
        }
    }
    false
}

/// Agents may shorten a commit id.
pub(super) fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a == b || (a.len().min(b.len()) >= 7 && (a.starts_with(&b) || b.starts_with(&a)))
}
