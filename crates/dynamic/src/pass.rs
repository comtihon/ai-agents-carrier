//! One look at the plan: take in what happened, ask the meta-agent where rules
//! do not suffice, and start what can start.

use std::time::Duration;

use carrier_agents::limits::{LimitPolicy, UsageLimit};
use carrier_agents::tokens::Tokens;
use carrier_core::interrupt::Decision as Verdict;
use carrier_core::model::RunPause;
use carrier_core::ports::Usage;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::{python_str, truthy};
use chrono::TimeDelta;

use crate::config::JobSpec;
use crate::dag::{kind_of, situations_of, Dag};
use crate::ledger::Ledger;
use crate::meta::{ActionKind, MetaAction, MetaAgent, MetaDecision, MetaError, MetaView};
use crate::outcome::JobEvent;
use crate::quota::{Entry, StepQuota};
use crate::record::{AttemptReason, CreatedBy, Decision, DecisionKind, DynamicStatus, Situation, SituationKind};

/// What the step does after a pass.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Next {
    /// Wait for the attempts that run.
    Watch,
    /// Wait for a person.
    Gate,
    /// Wait for the meta-agent's quota; nothing runs.
    Park(Box<RunPause>),
    /// Only jobs that wait for the quota of their runtimes are left.
    ParkJobs,
    /// See the record's status.
    Over,
}

/// A person's verdict on the decisions that were open when they were asked.
pub(crate) struct Resolution {
    pub decisions: Vec<String>,
    pub verdict: Verdict,
}

pub(crate) struct Pass<'p, 'a> {
    pub dag: &'p mut Dag<'a>,
    pub meta: &'p dyn MetaAgent,
    /// The account the meta-agent spends.
    pub meta_key: &'p str,
    pub quota: &'p mut StepQuota,
    pub limits: &'p LimitPolicy,
    pub ledger: &'p Ledger,
    /// See [`crate::Pace::retry`].
    pub retry: Duration,
}

/// Why the token budget is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asking {
    /// Something was used: may what runs go on?
    Used,
    /// May something start that uses more?
    MayStart,
}

/// Rounds of deciding in one pass, so that a meta-agent that adds nothing to
/// do cannot spin.
const ROUNDS: usize = 4;

/// How often the meta-agent is asked again later for a decision it gave no
/// usable answer for.
const META_RETRIES: u32 = 3;

impl Pass<'_, '_> {
    /// An error leaves the record as far as the pass got; the situations it
    /// could not settle are still in it.
    pub async fn run(&mut self, events: Vec<JobEvent>, resolution: Option<Resolution>) -> Result<Next> {
        if self.dag.record.status.is_over() {
            return Ok(Next::Over);
        }
        self.dag.now = self.quota.now();
        for event in events {
            self.dag.ingest(event);
        }
        self.dag.settle_reviews();
        self.over_budget(Asking::Used).await?;
        let mut parked = match resolution {
            Some(resolution) if !self.dag.failed() && !self.dag.record.budget_exceeded => {
                self.resolve(resolution).await?
            }
            _ => None,
        };
        let record = &self.dag.record;
        if record.status == DynamicStatus::Planning
            && record.jobs.is_empty()
            && record.situations.is_empty()
            && !self.dag.has_open_decision()
            && !record.finished
        {
            match self.dag.scope.config.plan {
                Some(_) => self.dag.start_authored(),
                None => self.dag.situation(SituationKind::Start, None, Object::new()),
            }
        }
        for round in 0..=ROUNDS {
            if parked.is_some() || self.dag.failed() || self.dag.has_open_decision() {
                break;
            }
            // The meta-agent may have dropped the validator others waited for.
            self.dag.settle_reviews();
            if !self.dag.record.situations.is_empty() && self.dag.meta_rests() {
                // What the meta-agent is not needed for goes on.
                self.launch_ready().await?;
                break;
            }
            if !self.dag.record.situations.is_empty() {
                if round == ROUNDS {
                    break;
                }
                parked = self.consult(None).await?;
                continue;
            }
            self.launch_ready().await?;
            let dag = &mut *self.dag;
            if round == ROUNDS || dag.failed() || dag.is_working() || dag.is_done() || dag.wake_at().is_some() {
                break;
            }
            dag.situation(SituationKind::PhaseDone, None, Object::new());
        }
        if parked.is_some() {
            // What the meta-agent is not needed for goes on.
            self.launch_ready().await?;
        }
        Ok(self.next(parked))
    }

    fn next(&mut self, parked: Option<Box<RunPause>>) -> Next {
        let dag = &mut *self.dag;
        if dag.failed() {
            dag.stop_all();
            return Next::Over;
        }
        if dag.has_open_decision() {
            dag.record.status = DynamicStatus::WaitingApproval;
            return Next::Gate;
        }
        if dag.is_working() {
            dag.record.status = DynamicStatus::Running;
            return Next::Watch;
        }
        if let Some(pause) = parked {
            return Next::Park(pause);
        }
        if !dag.record.situations.is_empty() && dag.meta_rests() {
            // It is asked again when its time comes.
            dag.record.status = DynamicStatus::Running;
            return Next::Watch;
        }
        if !dag.record.situations.is_empty() {
            let open: Vec<&str> = dag.record.situations.iter().map(|s| s.kind.name()).collect();
            let problem = format!("the meta-agent did not settle: {}", open.join(", "));
            dag.fail(problem);
            dag.stop_all();
            return Next::Over;
        }
        if !dag.record.finished && dag.wake_at().is_some() {
            dag.record.status = DynamicStatus::Running;
            return Next::ParkJobs;
        }
        dag.conclude();
        Next::Over
    }

    /// Whether the token budget is used up, which ends the step.
    async fn over_budget(&mut self, asking: Asking) -> Result<bool> {
        let scope = self.dag.scope;
        let Some(budget) = scope.config.limits.token_budget.filter(|_| !self.dag.record.finished) else {
            return Ok(false);
        };
        // Read anew each time: other runs may work on the same pull request.
        let used = self.ledger.used(&scope.account.subject).await?;
        if self.dag.record.open_decisions().any(|open| open.tokens_wanted().is_some()) {
            // A person is asked already.
            return Ok(true);
        }
        let budget = budget.saturating_add(used.granted);
        let total = used.tokens.total();
        let over = total > budget || (asking == Asking::MayStart && total == budget);
        if over {
            self.dag.out_of_tokens(&used, budget);
        }
        Ok(over)
    }

    async fn launch_ready(&mut self) -> Result<()> {
        self.dag.forget_passed_limits();
        let ready = self.dag.ready();
        if ready.is_empty() || self.over_budget(Asking::MayStart).await? {
            return Ok(());
        }
        for id in ready {
            if self.dag.is_limited(&id) || !self.dag.has_room(&id) {
                continue;
            }
            let Some(agent_id) = self.dag.record.job(&id).map(|j| j.agent_id.clone()) else { continue };
            let key = self.dag.scope.quota_key(&agent_id);
            match self.quota.admit(&key).await? {
                Entry::Open => self.dag.launch(&id),
                Entry::Queued(pause) => {
                    let retry = TimeDelta::seconds(i64::try_from(self.limits.retry_s).unwrap_or(3600));
                    let now = self.quota.now();
                    // Past already: the quota is back, but others were first.
                    let until = if pause.resume_at > now { pause.resume_at } else { now + retry };
                    self.dag.wait_for_quota(&id, &key, until);
                    let detail = format!("runtime {key} of agent {agent_id} is out of quota; queued behind it");
                    self.dag.record.log("usage_limit", Some(&id), &detail);
                }
                Entry::Refused(_) => {
                    self.dag.fail(format!(
                        "job {id}: runtime '{key}' of agent '{agent_id}' is out of quota; the workflow has \
                         fail_on_quota on, so the run fails instead of waiting"
                    ));
                    break;
                }
            }
        }
        Ok(())
    }

    // ── the meta-agent ──────────────────────────────────────────────────

    /// Have the open situations decided. `Some` when that has to wait for the
    /// meta-agent's quota; they stay open then.
    async fn consult(&mut self, rejection: Option<Object>) -> Result<Option<Box<RunPause>>> {
        if let Some(detail) = rejection {
            self.dag.situation(SituationKind::Rejected, None, detail);
        }
        if self.dag.meta_rests() || self.over_budget(Asking::MayStart).await? {
            return Ok(None);
        }
        // Asked now, so nothing is left to wait for.
        self.dag.record.meta_retry_at = None;
        match self.quota.admit(self.meta_key).await? {
            Entry::Open => {}
            Entry::Queued(pause) => return Ok(Some(pause)),
            Entry::Refused(message) => {
                self.dag.fail(message);
                return Ok(None);
            }
        }
        let situations = self.dag.record.situations.clone();
        let mut usage = Usage::default();
        let decided = {
            let dag = &*self.dag;
            let view = MetaView {
                request: &dag.scope.request,
                config: &dag.scope.config,
                roster: &dag.scope.roster,
                record: &dag.record,
                situations: &situations,
            };
            self.meta.decide(view, &|decision| dag.check(decision, &situations), &mut usage).await
        };
        self.dag.record.spend(&usage);
        self.ledger.decided(&self.dag.scope.account, Tokens::of_call(&usage)).await?;
        let decision = match decided {
            Ok(decision) => decision,
            Err(MetaError::Unreachable(error)) => return self.unreachable(error).await,
            Err(MetaError::Invalid(problem)) => {
                self.quota.done(self.meta_key, true).await?;
                self.undecided(&problem);
                return Ok(None);
            }
        };
        self.quota.done(self.meta_key, true).await?;
        self.dag.record.meta_answered();
        self.dag.record.situations.clear();
        self.settle(&decision, &situations);
        Ok(None)
    }

    async fn unreachable(&mut self, error: Error) -> Result<Option<Box<RunPause>>> {
        let Some(limit) = UsageLimit::of_error(&error, None, self.quota.now(), self.limits) else {
            // Says nothing about the quota.
            self.quota.done(self.meta_key, false).await?;
            if matches!(error, Error::Unavailable(_)) {
                self.undecided(&error.to_string());
                return Ok(None);
            }
            return Err(error);
        };
        match self.quota.hit(self.meta_key, &limit).await? {
            Entry::Queued(pause) => {
                let detail = "meta-LLM out of quota; asking again when it is back";
                self.dag.record.log("meta_quota_wait", None, detail);
                Ok(Some(pause))
            }
            Entry::Refused(message) => {
                self.dag.fail(message);
                Ok(None)
            }
            Entry::Open => Err(error),
        }
    }

    /// No decision that can be applied. No person can help with that, so the
    /// meta-agent is asked again later; the situations stay open, on the
    /// record, until then.
    fn undecided(&mut self, problem: &str) {
        let record = &mut self.dag.record;
        record.log("meta_repair_failed", None, problem);
        let failures = record.meta_failures + 1;
        if failures > META_RETRIES {
            record.meta_answered();
            return self
                .dag
                .fail(format!("the meta-agent gave no usable decision {failures} times in a row: {problem}"));
        }
        record.meta_failures = failures;
        let wait = self.retry * 4_u32.pow(failures - 1);
        record.meta_retry_at = Some(self.quota.now() + wait);
        let detail = format!("asking the meta-agent again in {}s (retry {failures} of {META_RETRIES})", wait.as_secs());
        record.log("meta_retry", None, &detail);
    }

    /// Apply a valid decision, or keep it until a person approved it.
    fn settle(&mut self, decision: &MetaDecision, situations: &[Situation]) {
        let config = &self.dag.scope.config;
        let kind = kind_of(decision, situations, &self.dag.record.jobs);
        let budget = config.limits.max_rearrangements + self.granted_rearrangements();
        if kind == Some(DecisionKind::Rearrange) && self.dag.record.rearrangements >= budget {
            let max = config.limits.max_rearrangements;
            if config.bypass() {
                let summary = &decision.summary;
                return self.dag.fail(format!("rearrangement budget ({max}) exhausted: {summary}"));
            }
            let wish = format!("rearrangement budget exhausted; the meta-agent wants to: {}", decision.summary);
            self.record(DecisionKind::Escalation, &wish, decision, situations);
            return;
        }
        let named = |fallback: &str| {
            let given = Some(decision.summary.as_str()).filter(|s| !s.is_empty());
            given.unwrap_or(fallback).to_owned()
        };
        if let Some(kind) = kind.filter(|kind| config.automation.asks_about(*kind)) {
            self.record(kind, &named(kind.name()), decision, situations);
            return;
        }
        let auto = format!("auto ({})", config.automation.name());
        let kind = kind.unwrap_or(DecisionKind::Answer);
        self.record(kind, &named("meta-agent decision"), decision, situations);
        if let Some(record) = self.dag.record.decisions.last_mut() {
            record.resolve(true, Some(auto));
        }
        self.apply(decision, situations, CreatedBy::Meta);
    }

    fn apply(&mut self, decision: &MetaDecision, situations: &[Situation], created_by: CreatedBy) {
        if let Err(problem) = self.dag.apply(decision, situations, created_by) {
            self.dag.fail(problem);
        }
    }

    /// An approved escalation about the budget grants it once more.
    fn granted_rearrangements(&self) -> u32 {
        let once = self.dag.scope.config.limits.max_rearrangements.max(1);
        let granted = self.dag.record.decisions.iter().filter(|d| {
            d.kind == DecisionKind::Escalation && d.approved == Some(true) && !d.payload.contains_key("job_id")
        });
        granted.map(|_| once).sum()
    }

    fn record(&mut self, kind: DecisionKind, summary: &str, decision: &MetaDecision, situations: &[Situation]) {
        let payload = [
            ("summary".to_owned(), json!(decision.summary)),
            ("actions".to_owned(), json!(decision.actions)),
            ("situations".to_owned(), json!(situations)),
        ];
        self.dag.record.decisions.push(Decision::new(kind, summary, payload.into_iter().collect()));
        self.dag.record.log(format!("decision:{}", kind.name()), None, summary);
    }

    // ── a person's verdict ──────────────────────────────────────────────

    async fn resolve(&mut self, resolution: Resolution) -> Result<Option<Box<RunPause>>> {
        let Resolution { decisions, verdict } = resolution;
        let mut parked = None;
        for id in decisions {
            if self.dag.failed() {
                break;
            }
            let open = self.dag.record.decisions.iter_mut().find(|d| d.id == id && !d.resolved);
            let Some(open) = open else { continue };
            open.resolve(verdict.approved, verdict.reason.clone());
            let open = open.clone();
            match open.kind {
                DecisionKind::Question => self.answered(&open, &verdict),
                DecisionKind::Stuck => {
                    if let Some(tokens) = open.tokens_wanted().filter(|_| verdict.approved) {
                        self.ledger.granted(&self.dag.scope.account, &open.id, tokens).await?;
                    }
                    self.dag.unstuck(&open, verdict.approved, verdict.reason.as_deref());
                }
                DecisionKind::Escalation if !verdict.approved => {
                    let reason = verdict.reason.as_ref().unwrap_or(&open.summary);
                    self.dag.fail(format!("escalation rejected: {reason}"));
                }
                DecisionKind::Escalation if open.job_id().is_some() => {
                    let job = open.job_id().and_then(|id| self.dag.record.job_mut(id));
                    if let Some(job) = job.filter(|j| j.active()) {
                        job.status = crate::record::JobStatus::Pending;
                        job.pending_reason = Some(AttemptReason::Retry);
                    }
                }
                _ if verdict.approved => parked = self.approved(&open, &verdict.corrections).await?.or(parked),
                _ => {
                    let reason = verdict.reason.as_deref().filter(|r| !r.is_empty());
                    let reason = reason.unwrap_or("rejected without a reason");
                    parked = self.rejected(&open, reason, situations_of(&open)).await?.or(parked);
                }
            }
        }
        Ok(parked)
    }

    async fn approved(&mut self, open: &Decision, corrections: &Object) -> Result<Option<Box<RunPause>>> {
        let situations = situations_of(open);
        let mut decision: MetaDecision = serde_json::from_value(Value::Object(open.payload.clone()))
            .map_err(|e| Error::Internal(format!("decision '{}' cannot be read: {e}", open.id)))?;
        let mut author = CreatedBy::Meta;
        if let Some(jobs) = corrections.get("jobs").filter(|jobs| truthy(jobs)) {
            author = CreatedBy::Human;
            let jobs: Vec<JobSpec> = match serde_json::from_value(jobs.clone()) {
                Ok(jobs) => jobs,
                Err(error) => {
                    let reason = format!("the edited plan cannot be read: {error}");
                    return self.rejected(open, &reason, situations).await;
                }
            };
            decision.actions.retain(|a| a.kind != ActionKind::AddJobs);
            decision.actions.insert(0, MetaAction { jobs, ..MetaAction::new(ActionKind::AddJobs) });
        }
        // Attempts went on while the person thought: what was right then may
        // not fit any more.
        let problems = self.dag.check(&decision, &situations);
        if problems.is_empty() {
            self.apply(&decision, &situations, author);
            return Ok(None);
        }
        let what =
            if author == CreatedBy::Human { "the edited plan breaks the rules" } else { "it does not fit any more" };
        self.rejected(open, &format!("{what}: {}", problems.join("; ")), situations).await
    }

    async fn rejected(
        &mut self,
        open: &Decision,
        reason: &str,
        situations: Vec<Situation>,
    ) -> Result<Option<Box<RunPause>>> {
        let replans = self.dag.record.replans;
        if replans >= self.dag.scope.config.limits.max_replans {
            self.dag.fail(format!("decision rejected {} times; last reason: {reason}", replans + 1));
            return Ok(None);
        }
        self.dag.record.replans += 1;
        // Open again, before anything that happened since.
        self.dag.record.situations.splice(0..0, situations);
        let summary = open.payload.get("summary").filter(|s| truthy(s)).cloned();
        let rejection = [
            ("rejected_decision".to_owned(), summary.unwrap_or_else(|| json!(open.summary))),
            ("actions".to_owned(), json!(open.payload.get("actions"))),
            ("reason".to_owned(), reason.into()),
        ];
        self.consult(Some(rejection.into_iter().collect())).await
    }

    fn answered(&mut self, question: &Decision, verdict: &Verdict) {
        let answers = verdict.corrections.get("answers").and_then(Value::as_object).filter(|a| !a.is_empty());
        let mut text = match answers {
            Some(answers) => {
                let lines: Vec<String> = answers.iter().map(|(q, a)| format!("{q}: {}", python_str(a))).collect();
                lines.join("; ")
            }
            None => verdict.reason.clone().unwrap_or_default(),
        };
        if !verdict.approved && text.is_empty() {
            text = "Nobody can answer this. Proceed with your best judgement and state your assumptions.".into();
        }
        let job = question.job_id().filter(|id| self.dag.record.job(id).is_some_and(|j| j.active()));
        match job {
            Some(job) => self.dag.answer(job, &text, "human", answers.cloned()),
            None => {
                let asked = json!(question.payload.get("question"));
                let detail = [("question".to_owned(), asked), ("answer".to_owned(), text.into())];
                self.dag.situation(SituationKind::HumanAnswer, None, detail.into_iter().collect());
            }
        }
    }
}
