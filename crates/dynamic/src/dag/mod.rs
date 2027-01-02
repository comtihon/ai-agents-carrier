//! The rules of a job plan: events in; launches, stops and answers out.
//!
//! [`Dag`] does no I/O. Rules settle the routine: a finished job frees those
//! that wait for it, a failed attempt is retried, a validator's `fail` sends
//! the work back. Everything else becomes a [`Situation`] for the meta-agent,
//! which [`crate::pass`] asks.

mod apply;
mod commits;
mod events;
mod help;
mod input;
mod launch;
mod result;
mod review;

use std::collections::{BTreeMap, BTreeSet};

use carrier_agents::limits::UsageLimit;
use carrier_core::{json, Object, Value};
use chrono::{DateTime, Utc};

use crate::config::DynamicConfig;
use crate::ledger::{Account, Used};
use crate::record::{
    AttemptReason, AttemptStatus, Decision, DecisionKind, DynamicRecord, DynamicStatus, Job, JobStatus, Rejection,
    Situation, SituationKind,
};
use crate::solution;
use crate::text::clip;

pub(crate) use apply::kind_of;
#[cfg(test)]
pub(crate) use apply::UPDATABLE;
pub(crate) use input::{output_fields, required_fields};
pub(crate) use result::{lifted_outputs, reset_for_retry, result_of};

/// What does not change while the step runs.
pub(crate) struct Scope {
    /// Nobody independent is left for a place: a person has to do it.
    pub vacancy: Option<String>,
    pub run_id: String,
    /// Whom the tokens are counted for.
    pub account: Account,
    pub config: DynamicConfig,
    /// Somebody does something with a `proposed_solution`.
    pub wants_solution: bool,
    pub request: String,
    /// Job → what only it gets. Not in the record: it can be long.
    pub contexts: BTreeMap<String, String>,
    pub roster: String,
    /// Agent → the quota it shares with others.
    pub keys: BTreeMap<String, String>,
    pub fail_on_quota: bool,
}

impl Scope {
    pub fn quota_key(&self, agent_id: &str) -> String {
        self.keys.get(agent_id).cloned().unwrap_or_else(|| format!("agent:{agent_id}"))
    }
}

/// An attempt to start.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Launch {
    pub job: Job,
    pub attempt: u32,
    pub child_run_id: String,
    pub payload: Object,
}

/// Something for the working agent of a job run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Letter {
    /// The answer it waits for.
    Answer { child_run_id: String, text: String },
    /// `urgent`: cut its current turn short.
    Message { child_run_id: String, text: String, urgent: bool },
}

/// A runtime's quota was used or found spent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum QuotaNews {
    Hit(String, UsageLimit),
    /// `answered`: it did its work, which proves that it has quota.
    Done {
        key: String,
        answered: bool,
    },
}

/// What has to be done about a change of the plan, after it was stored.
#[derive(Debug, Default)]
pub(crate) struct Orders {
    pub launches: Vec<Launch>,
    /// Job runs to stop.
    pub stops: Vec<String>,
    pub letters: Vec<Letter>,
    pub quota: Vec<QuotaNews>,
}

pub(crate) struct Dag<'a> {
    pub scope: &'a Scope,
    pub record: DynamicRecord,
    pub orders: Orders,
    /// The moment waits are judged by, set once per pass. If each question
    /// read the clock, a limit could pass between two of them: not over when
    /// the jobs are started, over when the step decides what to wait for.
    pub now: DateTime<Utc>,
    /// Jobs whose agent waits for the answer to a question.
    live: BTreeSet<String>,
}

impl<'a> Dag<'a> {
    pub fn new(scope: &'a Scope, record: DynamicRecord, now: DateTime<Utc>) -> Self {
        let live_job = |situation: &Situation| {
            (situation.kind == SituationKind::LiveQuestion).then(|| situation.job_id.clone()).flatten()
        };
        let mut live: BTreeSet<String> = record.situations.iter().filter_map(live_job).collect();
        // Those already shown to the meta-agent, whose answer waits for a person.
        live.extend(record.open_decisions().flat_map(situations_of).filter_map(|s| live_job(&s)));
        Self { scope, record, orders: Orders::default(), now, live }
    }

    pub fn failed(&self) -> bool {
        self.record.status == DynamicStatus::Failed
    }

    pub fn has_open_decision(&self) -> bool {
        self.record.open_decisions().next().is_some()
    }

    pub(crate) fn situation(&mut self, kind: SituationKind, at: Option<(&str, u32)>, detail: Object) {
        let job_id = at.map(|(job, _)| job);
        self.record.log(format!("situation:{}", kind.name()), job_id, clip(&json!(detail).to_string(), 500));
        self.record.situations.push(Situation {
            kind,
            job_id: job_id.map(str::to_owned),
            attempt: at.map(|(_, n)| n),
            detail,
            ts: Utc::now(),
        });
    }

    pub(crate) fn fail(&mut self, error: impl Into<String>) {
        let error = error.into();
        self.record.log("failed", None, &error);
        self.record.status = DynamicStatus::Failed;
        self.record.error = Some(error);
    }

    /// Whether the meta-agent is given time before it is asked again.
    pub fn meta_rests(&self) -> bool {
        self.record.meta_rests(self.now)
    }

    /// The work cannot go on without a person. With `ask_when_stuck` it waits
    /// for them, and then `jobs` go on; else the step ends.
    pub(crate) fn stuck(&mut self, question: &str, solution: Option<Value>, jobs: &[String]) {
        if !self.scope.config.ask_when_stuck {
            self.record.needs_human_solution = solution;
            return self.needs_human(question);
        }
        for id in jobs {
            self.stop(id);
            self.set_status(id, JobStatus::Waiting);
        }
        self.ask_person(question, [("solution", json!(solution)), ("job_ids", json!(jobs))]);
    }

    fn ask_person<const N: usize>(&mut self, question: &str, more: [(&str, Value); N]) {
        let mut payload = Object::from_iter([("question".to_owned(), question.into())]);
        payload.extend(more.map(|(key, value)| (key.to_owned(), value)));
        self.record.decisions.push(Decision::new(DecisionKind::Stuck, question, payload));
        self.record.log("stuck", None, question);
    }

    /// A person decided what the step was stuck on.
    pub(crate) fn unstuck(&mut self, asked: &Decision, approved: bool, reason: Option<&str>) {
        let question = asked.payload.get("question").and_then(Value::as_str).unwrap_or(&asked.summary);
        let solution = asked.payload.get("solution").filter(|solution| !solution.is_null());
        if !approved {
            self.record.budget_exceeded = asked.tokens_wanted().is_some();
            self.record.needs_human_solution = solution.cloned();
            let why = reason.map(str::trim).filter(|why| !why.is_empty());
            let why = why.map(|why| format!("\n\nA person rejected the solution: {why}")).unwrap_or_default();
            return self.needs_human(&format!("{question}{why}"));
        }
        if asked.tokens_wanted().is_some() {
            return;
        }
        let stored = asked.payload.get("rejections").cloned().unwrap_or_default();
        let rejections: Vec<Rejection> = serde_json::from_value(stored).unwrap_or_default();
        if self.review_again(rejections, reason) {
            return;
        }
        let told = solution::approved(solution, reason);
        let jobs = asked.payload.get("job_ids").and_then(Value::as_array).into_iter().flatten();
        let jobs: Vec<&str> = jobs.filter_map(Value::as_str).collect();
        for id in &jobs {
            if self.record.job(id).is_some_and(|job| job.status == JobStatus::Waiting) {
                self.note(id, "human", &told);
                self.queue(id, AttemptReason::Message);
            }
        }
        if jobs.is_empty() {
            let detail = [("question".to_owned(), question.into()), ("answer".to_owned(), told.into())];
            self.situation(SituationKind::HumanAnswer, None, detail.into_iter().collect());
        }
    }

    /// End the step without failing it: a person must act, and the workflow
    /// can route on that.
    pub(crate) fn needs_human(&mut self, question: &str) {
        self.record.needs_human = true;
        self.record.needs_human_question = Some(question.to_owned());
        self.close();
        self.record.log("needs_human", None, question);
    }

    /// Stop everything: how the step ends is decided.
    fn close(&mut self) {
        // An old gate must not start jobs after the end.
        for decision in self.record.decisions.iter_mut().filter(|d| !d.resolved) {
            decision.resolve(false, Some("superseded by the end of the step".into()));
        }
        self.record.finished = true;
        self.record.situations.clear();
        self.stop_all();
    }

    /// The subject has used its token budget: whether to spend more is a
    /// person's decision, in every mode.
    pub(crate) fn out_of_tokens(&mut self, used: &Used, budget: u64) {
        let account = &self.scope.account;
        let what = if account.subject == account.run_id { "this run" } else { account.subject.as_str() }.to_owned();
        if self.scope.config.asks_for_tokens() {
            let total = used.tokens.total();
            // At least half as much again, and enough to go on with.
            let more = (budget / 2).max(1) + total.saturating_sub(budget);
            for id in self.ids(|j| j.status == JobStatus::Running) {
                self.stop(&id);
                self.queue(&id, AttemptReason::Restart);
            }
            let question = format!("The agents used {total} tokens for {what}, of {budget} they may use.");
            let solution = json!({
                "do_first": "",
                "solution": format!("Allow {more} tokens more for {what}, once."),
                "then": "The agents go on where they stopped.",
            });
            return self.ask_person(&question, [("solution", solution), ("tokens", more.into())]);
        }
        self.record.budget_exceeded = true;
        self.needs_human(&format!(
            "The agents used {} tokens for {what}, and limits.token_budget allows {budget}. Do you want to raise the \
             budget and retry, or finish the work without them?",
            used.tokens.total()
        ));
    }

    /// The job waits for a decision about its failure.
    fn give_up_on(&mut self, job_id: &str, attempt: u32, problem: &str) {
        if self.goes_on_without(job_id, problem) {
            return;
        }
        let Some(job) = self.record.job_mut(job_id) else { return };
        job.status = JobStatus::Waiting;
        let attempts = job.attempts.len();
        let detail = Object::from_iter([("error".into(), problem.into()), ("attempts".into(), attempts.into())]);
        self.situation(SituationKind::Failure, Some((job_id, attempt)), detail);
    }

    // ── jobs ────────────────────────────────────────────────────────────

    /// End the attempt in progress, if any. The job's status is the caller's.
    fn stop(&mut self, job_id: &str) {
        self.live.remove(job_id);
        let Some(job) = self.record.job_mut(job_id).filter(|j| j.status == JobStatus::Running) else { return };
        let Some(last) = job.attempts.last_mut().filter(|a| a.status == AttemptStatus::Running) else { return };
        last.status = AttemptStatus::Cancelled;
        last.finished_at = Some(Utc::now());
        self.orders.stops.extend(last.child_run_id.clone());
    }

    pub(crate) fn stop_all(&mut self) {
        for id in self.ids(|j| matches!(j.status, JobStatus::Running | JobStatus::Pending | JobStatus::Waiting)) {
            self.stop(&id);
            self.set_status(&id, JobStatus::Cancelled);
        }
    }

    fn ids(&self, which: impl Fn(&Job) -> bool) -> Vec<String> {
        self.record.jobs.iter().filter(|j| which(j)).map(|j| j.id.clone()).collect()
    }

    fn set_status(&mut self, job_id: &str, status: JobStatus) {
        if let Some(job) = self.record.job_mut(job_id) {
            job.status = status;
        }
    }

    /// The job runs again. What was open about it is settled by that.
    fn reset(&mut self, job_id: &str, reason: AttemptReason) {
        self.stop(job_id);
        self.queue(job_id, reason);
        self.record.situations.retain(|s| s.job_id.as_deref() != Some(job_id));
    }

    fn queue(&mut self, job_id: &str, reason: AttemptReason) {
        if let Some(job) = self.record.job_mut(job_id) {
            job.status = JobStatus::Pending;
            job.pending_reason = Some(reason);
        }
    }

    fn note(&mut self, job_id: &str, source: impl Into<String>, text: &str) {
        if let Some(job) = self.record.job_mut(job_id) {
            job.note(source, text);
        }
    }

    /// Active jobs after `job_id`, directly or not.
    fn dependents(&self, job_id: &str) -> Vec<String> {
        let (mut found, mut open) = (Vec::<String>::new(), vec![job_id.to_owned()]);
        while let Some(current) = open.pop() {
            for job in self.record.active_jobs() {
                let new = job.id != job_id && !found.contains(&job.id);
                if new && job.depends_on.contains(&current) {
                    found.push(job.id.clone());
                    open.push(job.id.clone());
                }
            }
        }
        found
    }

    /// `job_id` is done again, so what was built on it is, too. `except` is
    /// handled by the caller.
    fn redo_dependents(&mut self, job_id: &str, except: &[String], note: &str) {
        for id in self.dependents(job_id) {
            let idle = self.record.job(&id).is_none_or(|j| j.status == JobStatus::Pending);
            if idle || except.contains(&id) {
                continue;
            }
            self.reset(&id, AttemptReason::UpstreamChanged);
            self.note(&id, "system", note);
        }
    }

    /// Answer the job's question: to its working agent, or for the next attempt.
    pub(crate) fn answer(&mut self, job_id: &str, text: &str, source: &str, answers: Option<Object>) {
        self.note(job_id, source, &format!("Answer: {text}"));
        if self.live.contains(job_id) {
            return self.deliver(job_id, text);
        }
        let Some(job) = self.record.job_mut(job_id) else { return };
        if !matches!(job.status, JobStatus::Waiting | JobStatus::Pending) {
            return;
        }
        let asked = job.last().map(|a| a.questions.clone()).unwrap_or_default();
        let same = |questions: Vec<String>| questions.into_iter().map(|q| (q, Value::from(text))).collect();
        let answers = answers.unwrap_or_else(|| match asked {
            asked if asked.is_empty() => same(vec!["answer".into()]),
            asked => same(asked),
        });
        job.pending_answers = Some(answers);
        job.status = JobStatus::Pending;
        job.pending_reason = Some(AttemptReason::Answer);
    }

    fn deliver(&mut self, job_id: &str, text: &str) {
        self.live.remove(job_id);
        self.settle_live(job_id);
        let child = self.record.job(job_id).and_then(Job::last).and_then(|a| a.child_run_id.clone());
        self.orders.letters.extend(child.map(|child_run_id| Letter::Answer { child_run_id, text: text.to_owned() }));
    }

    fn settle_live(&mut self, job_id: &str) {
        let about = |s: &Situation| s.kind == SituationKind::LiveQuestion && s.job_id.as_deref() == Some(job_id);
        self.record.situations.retain(|s| !about(s));
    }
}

/// The situations a recorded decision is about.
pub(crate) fn situations_of(decision: &Decision) -> Vec<Situation> {
    let stored = decision.payload.get("situations").and_then(Value::as_array).into_iter().flatten();
    stored.filter_map(|s| serde_json::from_value(s.clone()).ok()).collect()
}
