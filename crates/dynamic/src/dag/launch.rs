//! Which jobs may start now, and what holds the others back.

use std::collections::BTreeSet;

use carrier_agents::limits::RESUME_NOTE;
use chrono::{DateTime, Utc};

use super::{Dag, Launch};
use crate::checks;
use crate::config::JobCategory;
use crate::record::{AttemptReason, AttemptStatus, CreatedBy, DynamicStatus, Job, JobAttempt, JobStatus};

impl Dag<'_> {
    /// The author wrote the plan: it is checked, not approved.
    pub fn start_authored(&mut self) {
        let plan = self.scope.config.plan.clone().unwrap_or_default();
        let categories: Vec<JobCategory> = plan.iter().map(|j| j.category).collect();
        let mut problems = checks::jobs(&plan, &self.scope.config, &[]);
        problems.extend(checks::minimums(&categories, &self.scope.config));
        if !problems.is_empty() {
            return self.fail(format!("the authored plan is invalid: {}", problems.join("; ")));
        }
        self.record.log("plan_authored", None, &format!("{} job(s)", plan.len()));
        self.record.jobs.extend(plan.into_iter().map(|spec| Job::new(spec, CreatedBy::Author)));
        self.record.status = DynamicStatus::Running;
    }

    /// Nothing is left to plan.
    pub fn is_done(&self) -> bool {
        let settled = |j: &Job| matches!(j.status, JobStatus::Finished | JobStatus::Skipped);
        self.record.finished || (self.scope.config.plan.is_some() && self.record.active_jobs().all(settled))
    }

    pub fn is_working(&self) -> bool {
        self.record.running().next().is_some()
    }

    /// Jobs whose dependencies are done, in the order they were planned.
    pub fn ready(&self) -> Vec<String> {
        let done = |id: &String| {
            self.record.job(id).is_some_and(|j| matches!(j.status, JobStatus::Finished | JobStatus::Skipped))
        };
        self.ids(|j| j.status == JobStatus::Pending && j.depends_on.iter().all(done))
    }

    /// Whether the step's own limits let one more job of this agent run.
    pub fn has_room(&self, job_id: &str) -> bool {
        let Some(agent_id) = self.record.job(job_id).map(|j| &j.agent_id) else { return false };
        let config = &self.scope.config;
        let of_agent = self.record.running().filter(|j| j.agent_id == *agent_id).count();
        let instances = config.agent(agent_id).map_or(1, |a| a.instances());
        self.record.running().count() < config.limits.max_parallel as usize && of_agent < instances as usize
    }

    /// Start the next attempt of a ready job.
    pub fn launch(&mut self, job_id: &str) {
        let Some(job) = self.record.job_mut(job_id) else { return };
        if job.pending_reason == Some(AttemptReason::UsageLimit) {
            job.note("system", RESUME_NOTE);
            job.pending_reason = Some(AttemptReason::Resume);
        }
        job.resume_at = None;
        let news = job.notes.iter().filter(|n| n.after_attempt >= job.attempts.len());
        let news: Vec<String> = news.map(|n| format!("[{}] {}", n.source, n.text)).collect();
        let attempt = JobAttempt {
            n: job.attempts.last().map_or(0, |a| a.n) + 1,
            child_run_id: Some(uuid::Uuid::new_v4().to_string()),
            status: AttemptStatus::Running,
            started_at: Utc::now(),
            finished_at: None,
            reason: job.pending_reason.take().unwrap_or_default(),
            feedback: (!news.is_empty()).then(|| news.join("\n\n")),
            output: None,
            error: None,
            questions: Vec::new(),
            usage_limit: None,
            needs_human: false,
        };
        let answers = job.pending_answers.take().filter(|a| !a.is_empty());
        let mut payload = self.job_input(job_id, &attempt);
        payload.extend(answers.map(|answers| ("clarification_context".to_owned(), answers.into())));
        let detail = format!("attempt {} ({})", attempt.n, attempt.reason.name());
        let (n, child_run_id) = (attempt.n, attempt.child_run_id.clone().unwrap_or_default());
        let Some(job) = self.record.job_mut(job_id) else { return };
        job.attempts.push(attempt);
        job.status = JobStatus::Running;
        let launch = Launch { job: job.clone(), attempt: n, child_run_id, payload };
        self.orders.launches.push(launch);
        self.record.status = DynamicStatus::Running;
        self.record.log("attempt_started", Some(job_id), &detail);
    }

    /// The attempt in progress, to be taken up again.
    pub fn relaunch(&self, job_id: &str) -> Option<Launch> {
        let job = self.record.job(job_id)?;
        let attempt = job.last()?;
        let child_run_id = attempt.child_run_id.clone()?;
        Some(Launch { job: job.clone(), attempt: attempt.n, child_run_id, payload: self.job_input(job_id, attempt) })
    }

    // ── quota ───────────────────────────────────────────────────────────

    /// Until when the job's agent is out of quota, as far as the plan knows.
    fn limited_until(&self, job: &Job, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let of_key = |key: &str| self.record.limited.get(key).copied();
        let own = of_key(&format!("agent:{}", job.agent_id));
        let shared = of_key(&self.scope.quota_key(&job.agent_id));
        [job.resume_at, own, shared].into_iter().flatten().max().filter(|until| *until > now)
    }

    pub fn is_limited(&self, job_id: &str) -> bool {
        self.record.job(job_id).is_some_and(|j| self.limited_until(j, Utc::now()).is_some())
    }

    /// The earliest moment a job that waits for quota may start.
    pub fn wake_at(&self) -> Option<DateTime<Utc>> {
        let now = Utc::now();
        let pending = self.record.jobs.iter().filter(|j| j.status == JobStatus::Pending);
        pending.filter_map(|j| self.limited_until(j, now)).min()
    }

    /// `job` runs again at `until`, unless its quota is back earlier.
    pub fn wait_for_quota(&mut self, job_id: &str, key: &str, until: DateTime<Utc>) {
        let Some(job) = self.record.job_mut(job_id) else { return };
        job.status = JobStatus::Pending;
        job.pending_reason = Some(AttemptReason::UsageLimit);
        job.resume_at = Some(until);
        job.limit_since = job.limit_since.or_else(|| Some(Utc::now()));
        for key in BTreeSet::from([format!("agent:{}", job.spec.agent_id), key.to_owned()]) {
            let known = self.record.limited.entry(key).or_insert(until);
            *known = until.max(*known);
        }
    }

    /// Whoever keeps the queue says there may be quota again: ask it for every
    /// job instead of waiting for the times once told.
    pub fn lift_limits(&mut self) {
        self.record.limited.clear();
        for job in self.record.jobs.iter_mut().filter(|j| j.is_waiting_for_quota()) {
            job.resume_at = None;
        }
    }

    pub fn forget_passed_limits(&mut self) {
        let now = Utc::now();
        self.record.limited.retain(|_, until| *until > now);
    }

    /// Jobs that wait for quota, the first to go on first.
    pub fn waiting_for_quota(&self) -> Vec<&Job> {
        let mut waiting: Vec<&Job> = self.record.jobs.iter().filter(|j| j.is_waiting_for_quota()).collect();
        waiting.sort_by_key(|j| j.resume_at);
        waiting
    }

    /// What is out of quota as far as the plan knows, by the names the queues
    /// have for it.
    pub fn spent_keys(&self) -> BTreeSet<String> {
        let now = Utc::now();
        let spent = self.record.limited.iter().filter(|(_, until)| **until > now).map(|(key, _)| key);
        // An agent's own entry stands for the account it shares.
        let accounts = spent.filter(|key| !key.starts_with("agent:")).cloned();
        accounts.chain(self.waiting_for_quota().into_iter().map(|j| self.scope.quota_key(&j.agent_id))).collect()
    }

    /// Quota keys that jobs still need.
    pub fn keys_in_use(&self) -> BTreeSet<String> {
        let open = |j: &&Job| matches!(j.status, JobStatus::Pending | JobStatus::Running | JobStatus::Waiting);
        self.record.jobs.iter().filter(open).map(|j| self.scope.quota_key(&j.agent_id)).collect()
    }
}
