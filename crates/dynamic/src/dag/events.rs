//! What an attempt's end or question means for the plan.

use carrier_agents::limits::UsageLimit;
use carrier_core::{json, Object, Value};
use chrono::Utc;

use super::{situations_of, Dag, QuotaNews};
use crate::config::JobCategory;
use crate::outcome::{last_words, JobEvent, JobOutcome, News, OutcomeStatus};
use crate::record::{AttemptReason, AttemptStatus, DecisionKind, Job, JobStatus, SituationKind};
use crate::text::{bounded, clip};

impl Dag<'_> {
    pub fn ingest(&mut self, event: JobEvent) {
        let JobEvent { job_id, attempt: n, news } = event;
        if matches!(&news, News::Asked(question) if self.knows_question(&job_id, question)) {
            // Whoever looks after the attempt anew reports what waits already.
            return;
        }
        let Some(job) = self.record.job_mut(&job_id) else {
            tracing::warn!(job = job_id, "an event of an unknown job was ignored");
            return;
        };
        let running = job.status == JobStatus::Running;
        let is_last = job.last().is_some_and(|a| a.n == n);
        let Some(attempt) = job.attempt_mut(n) else {
            tracing::warn!(job = job_id, attempt = n, "an event of an unknown attempt was ignored");
            return;
        };
        let working = attempt.status == AttemptStatus::Running;
        match news {
            News::Asked(question) if running && working => {
                self.live.insert(job_id.clone());
                let mut detail = Object::from_iter([("question".to_owned(), question.into())]);
                let child = self.record.job(&job_id).and_then(Job::last).and_then(|a| a.child_run_id.clone());
                detail.insert("child_run_id".into(), json!(child));
                self.settle_live(&job_id);
                self.situation(SituationKind::LiveQuestion, Some((&job_id, n)), detail);
            }
            News::Lost if working => {
                attempt.status = AttemptStatus::Cancelled;
                attempt.finished_at = Some(Utc::now());
                if running {
                    // Not the agent's failure: it costs no retry.
                    self.queue(&job_id, AttemptReason::Restart);
                }
                self.live.remove(&job_id);
                self.settle_live(&job_id);
                self.record.log("attempt_lost", Some(&job_id), "attempt was in flight when the run restarted");
            }
            // An attempt can be marked as ended while its job was not settled:
            // the writer stopped in between.
            News::Ended(outcome) if working || (running && is_last && attempt.status != AttemptStatus::Cancelled) => {
                self.ended(&job_id, n, &outcome);
            }
            News::Asked(_) | News::Used | News::Lost | News::Ended(_) => {}
        }
    }

    /// Whether this question of the working agent waits for an answer.
    fn knows_question(&self, job_id: &str, question: &str) -> bool {
        let shown = self.record.open_decisions().flat_map(situations_of);
        self.live.contains(job_id)
            && self.record.situations.iter().cloned().chain(shown).any(|s| {
                let same = s.detail.get("question").and_then(Value::as_str) == Some(question);
                s.kind == SituationKind::LiveQuestion && s.job_id.as_deref() == Some(job_id) && same
            })
    }

    fn ended(&mut self, job_id: &str, n: u32, outcome: &JobOutcome) {
        self.live.remove(job_id);
        self.settle_live(job_id);
        let Some(job) = self.record.job_mut(job_id) else { return };
        let key = self.scope.quota_key(&job.spec.agent_id);
        let running = job.status == JobStatus::Running;
        let Some(attempt) = job.attempt_mut(n) else { return };
        attempt.status = match outcome.status {
            OutcomeStatus::Finished => AttemptStatus::Finished,
            OutcomeStatus::Failed => AttemptStatus::Failed,
            OutcomeStatus::NeedsInput => AttemptStatus::NeedsInput,
        };
        attempt.finished_at = Some(Utc::now());
        attempt.output.clone_from(&outcome.output);
        attempt.error.clone_from(&outcome.error);
        attempt.questions.clone_from(&outcome.questions);
        attempt.needs_human = outcome.needs_human;
        if !running {
            return;
        }
        let spent = outcome.spent.as_ref().filter(|_| outcome.status == OutcomeStatus::Failed);
        if spent.is_none() {
            let answered = outcome.status != OutcomeStatus::Failed;
            self.orders.quota.push(QuotaNews::Done { key, answered });
        }
        match (outcome.status, spent) {
            (OutcomeStatus::NeedsInput, _) => {
                if self.goes_on_without(job_id, &outcome.questions.join(" / ")) {
                    return;
                }
                self.set_status(job_id, JobStatus::Waiting);
                let detail = Object::from_iter([("questions".to_owned(), json!(outcome.questions))]);
                self.situation(SituationKind::Question, Some((job_id, n)), detail);
            }
            (OutcomeStatus::Failed, Some(spent)) => self.out_of_quota(job_id, n, &spent.key, &spent.limit),
            (OutcomeStatus::Failed, None) => self.attempt_failed(job_id, n, outcome),
            (OutcomeStatus::Finished, _) => self.attempt_finished(job_id, n, outcome),
        }
    }

    fn past_the_limit(&mut self, job_id: &str) {
        if let Some(job) = self.record.job_mut(job_id) {
            (job.limit_since, job.limit_waits) = (None, 0);
        }
    }

    fn attempt_failed(&mut self, job_id: &str, n: u32, outcome: &JobOutcome) {
        self.past_the_limit(job_id);
        let error = outcome.error.as_deref().unwrap_or_default();
        let validates = self.record.job(job_id).is_some_and(|j| j.category == JobCategory::Validation);
        if validates && outcome.turned_down() {
            // A verdict, whatever the step made of it. Asking the validator
            // again about the same work would change nothing.
            let feedback = feedback(outcome).or_else(|| outcome.error.clone());
            let feedback = feedback.unwrap_or_else(|| "validation failed".into());
            self.record.log("verdict_fail_in_failed_attempt", Some(job_id), clip(&feedback, 300));
            return self.turned_down(job_id, n, &feedback, &outcome.handback());
        }
        self.record.log("attempt_failed", Some(job_id), error);
        if outcome.needs_human {
            if self.goes_on_without(job_id, &outcome.human_reason()) {
                return;
            }
            if outcome.asks_without_reason() && self.may_retry(job_id) {
                self.queue(job_id, AttemptReason::Retry);
                return self.note(job_id, "system", NO_REASON);
            }
            // No retry and no other plan grants a permission; working around
            // it would hide what is missing.
            let question = format!("job {job_id}: {}", self.reason_for_a_person(job_id, outcome));
            return self.stuck(&question, outcome.proposed_solution(), &[job_id.to_owned()]);
        }
        if self.may_retry(job_id) {
            self.queue(job_id, AttemptReason::Retry);
            return self.note(job_id, "system", &format!("Your previous attempt failed: {error}"));
        }
        self.give_up_on(job_id, n, error);
    }

    /// From an earlier attempt when this one says nothing at all.
    fn reason_for_a_person(&self, job_id: &str, outcome: &JobOutcome) -> String {
        if !outcome.asks_without_reason() || outcome.output.as_ref().and_then(last_words).is_some() {
            return outcome.human_reason();
        }
        let earlier = self.record.job(job_id).and_then(Job::last_words);
        JobOutcome {
            output: earlier.map(|words| Object::from_iter([("result".to_owned(), words.into())])),
            ..outcome.clone()
        }
        .human_reason()
    }

    /// Whether the retries since the job last ran for another reason are
    /// within the budget, which every approved escalation about it extends.
    fn may_retry(&self, job_id: &str) -> bool {
        let Some(job) = self.record.job(job_id) else { return false };
        let retries = job.attempts.iter().skip(1).rev().take_while(|a| a.reason == AttemptReason::Retry).count();
        let granted =
            self.record.decisions.iter().filter(|d| {
                d.kind == DecisionKind::Escalation && d.approved == Some(true) && d.job_id() == Some(job_id)
            });
        retries < self.scope.config.limits.max_retries as usize + granted.count()
    }

    fn attempt_finished(&mut self, job_id: &str, n: u32, outcome: &JobOutcome) {
        self.past_the_limit(job_id);
        self.set_status(job_id, JobStatus::Finished);
        let summary = outcome.text("summary").unwrap_or_default();
        self.record.log("attempt_finished", Some(job_id), clip(&summary, 300));
        let Some(category) = self.record.job(job_id).map(|j| j.category) else { return };
        if category == JobCategory::Execution {
            if self.proposes_change(job_id, outcome) || self.finds_the_repository_broken(job_id, outcome) {
                return;
            }
            self.note_commit(job_id, n, outcome);
        }
        if !outcome.unread.is_empty() {
            // The messages are in its notes already.
            self.queue(job_id, AttemptReason::Message);
            return self.record.log("messages_unread", Some(job_id), clip(&outcome.unread.join(" / "), 500));
        }
        let looks_up = self.record.job(job_id).is_some_and(|j| j.delegated_by.is_some());
        // Nobody stops the work to help one it can do without.
        let is_optional = self.record.job(job_id).is_some_and(|j| j.optional);
        let may_ask = self.record.job(job_id).is_some_and(|j| j.helper.is_some());
        if let Some(request) = outcome.help_request().filter(|_| may_ask) {
            if self.ask_helper(job_id, &request) {
                return;
            }
        } else if let Some(request) = outcome.help_request().filter(|_| !looks_up && !is_optional) {
            let next = self.addressed(job_id, category, outcome, &request);
            if next.is_empty() {
                self.set_status(job_id, JobStatus::Waiting);
                let output = bounded(json!(outcome.output), 4000);
                let detail = Object::from_iter([("request".to_owned(), request.into()), ("output".into(), output)]);
                return self.situation(SituationKind::NeedsHelp, Some((job_id, n)), detail);
            }
            for id in next {
                self.note(&id, format!("handoff:{job_id}"), &request);
            }
            self.record.log("handoff", Some(job_id), clip(&request, 300));
        }
        if category == JobCategory::Validation && outcome.turned_down() {
            let feedback = feedback(outcome).unwrap_or_else(|| "validation failed".into());
            self.turned_down(job_id, n, &feedback, &outcome.handback());
        }
    }

    /// The jobs after `job_id`, if its request is a note for one of them and
    /// not a call for help: work that was pushed is done, and they run next
    /// anyway.
    fn addressed(&self, job_id: &str, category: JobCategory, outcome: &JobOutcome, request: &str) -> Vec<String> {
        let pushes = matches!(category, JobCategory::Execution | JobCategory::Integration);
        if !pushes || outcome.text("head_sha").is_none() {
            return Vec::new();
        }
        let next = |job: &&Job| {
            job.depends_on.iter().any(|dep| dep == job_id)
                && !matches!(job.status, JobStatus::Finished | JobStatus::Cancelled | JobStatus::Removed)
        };
        let next: Vec<&Job> = self.record.jobs.iter().filter(next).collect();
        if next.iter().any(|j| request.contains(&j.id) || request.contains(&j.agent_id)) {
            next.into_iter().map(|j| j.id.clone()).collect()
        } else {
            Vec::new()
        }
    }

    // ── quota ───────────────────────────────────────────────────────────

    /// The job runs again when the quota is back: no retry is used up, and
    /// nobody is asked.
    fn out_of_quota(&mut self, job_id: &str, n: u32, key: &str, limit: &UsageLimit) {
        self.orders.quota.push(QuotaNews::Hit(key.to_owned(), limit.clone()));
        let Some(job) = self.record.job_mut(job_id) else { return };
        let agent_id = job.spec.agent_id.clone();
        if let Some(attempt) = job.attempt_mut(n) {
            attempt.usage_limit = Some(json!(limit));
        }
        if self.scope.fail_on_quota {
            let why = if limit.message.is_empty() { "usage limit" } else { &limit.message };
            return self.fail(format!(
                "job {job_id}: runtime '{key}' of agent '{agent_id}' is out of quota ({why}); the workflow has \
                 fail_on_quota on, so the run fails instead of waiting"
            ));
        }
        if limit.resets_at.is_none() {
            job.limit_waits += 1;
        }
        self.wait_for_quota(job_id, key, limit.resume_at);
        let reset = limit.resets_at.map_or("reset unknown, retry".into(), |at| format!("reset {}", at.to_rfc3339()));
        let detail = format!(
            "agent {agent_id} hit its usage limit; resuming at {} ({reset}): {}",
            limit.resume_at.to_rfc3339(),
            limit.message
        );
        self.record.log("usage_limit", Some(job_id), &detail);
    }
}

/// To an agent that asked for a person and did not say why.
const NO_REASON: &str = "You asked for a person, but gave no reason, so nobody would know what to do. Look again \
                         whether you can finish the work yourself. If only a person can, say in the reason of your \
                         status what stops you and exactly what they must do or decide.";

fn feedback(outcome: &JobOutcome) -> Option<String> {
    outcome.text("feedback").or_else(|| outcome.text("summary"))
}
