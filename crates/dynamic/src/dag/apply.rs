//! Checking decisions and carrying them out.

use carrier_core::{json, Object, Value};

use super::{Dag, Letter};
use crate::checks::{self, list};
use crate::config::{JobCategory, JobSpec};
use crate::meta::{ActionKind, MetaAction, MetaDecision, NOBODY_ANSWERS};
use crate::record::{
    AttemptReason, AttemptStatus, CreatedBy, Decision, DecisionKind, DynamicStatus, Job, JobStatus, Situation,
    SituationKind,
};
use crate::text::shorten;

/// Fields of a job that `update_job` may change.
pub(crate) const UPDATABLE: [&str; 6] = ["prompt", "title", "agent_id", "depends_on", "owns", "datasources"];

/// What a person would be asked to approve; `None` for answers and messages.
pub(crate) fn kind_of(decision: &MetaDecision, situations: &[Situation], jobs: &[Job]) -> Option<DecisionKind> {
    let unfinished = || jobs.iter().any(|j| j.active() && j.status != JobStatus::Finished);
    let drops_work = decision.has(ActionKind::Finish) && unfinished();
    if !drops_work && !decision.actions.iter().any(|a| a.kind.rearranges()) {
        return None;
    }
    // A rejection or an answer is about what was decided before.
    let mut about =
        situations.iter().filter(|s| !matches!(s.kind, SituationKind::Rejected | SituationKind::HumanAnswer));
    let only_adds = decision.actions.iter().all(|a| matches!(a.kind, ActionKind::AddJobs | ActionKind::Finish));
    let phase = only_adds && about.all(|s| s.kind.is_phase());
    Some(if phase { DecisionKind::Plan } else { DecisionKind::Rearrange })
}

impl Dag<'_> {
    /// Every problem with `decision`; it is tried on a copy of the plan.
    pub fn check(&self, decision: &MetaDecision, situations: &[Situation]) -> Vec<String> {
        if decision.actions.is_empty() {
            return vec!["the decision has no actions".into()];
        }
        let mut problems: Vec<String> = decision.actions.iter().flat_map(|a| self.check_action(a)).collect();
        if !problems.is_empty() {
            return problems;
        }
        let mut trial = Dag::new(self.scope, self.record.clone(), self.now);
        trial.live.clone_from(&self.live);
        if let Err(problem) = trial.perform(decision, CreatedBy::Meta) {
            return vec![problem];
        }
        problems.extend(checks::structure(&trial.record.jobs, &self.scope.config));
        if decision.has(ActionKind::NeedsHuman) && decision.actions.len() > 1 {
            problems.push("needs_human: must be the only action in a decision".into());
        }
        if decision.has(ActionKind::Finish) {
            // Whatever makes an agent work would be undone at once.
            let fits = |kind: ActionKind| matches!(kind, ActionKind::Finish | ActionKind::Remove);
            for action in decision.actions.iter().filter(|action| !fits(action.kind)) {
                problems.push(format!(
                    "finish: ends everything at once, so nothing would come of {}; leave finish out, you are asked \
                     again when the jobs are done",
                    action.kind.name()
                ));
            }
        }
        let ends = [ActionKind::Finish, ActionKind::Fail, ActionKind::NeedsHuman];
        if !ends.into_iter().any(|kind| decision.has(kind)) {
            problems.extend(self.unsettled(decision, situations));
        }
        problems
    }

    /// Situations the decision leaves as they are.
    fn unsettled(&self, decision: &MetaDecision, situations: &[Situation]) -> Vec<String> {
        let ask = if self.scope.config.bypass() { "use needs_human" } else { "ask a human" };
        let mut problems = Vec::new();
        for situation in situations.iter().filter(|s| s.kind.blocks()) {
            let Some(id) = &situation.job_id else { continue };
            let settled = decision.actions.iter().any(|a| a.targets().any(|t| t == id));
            if !settled && self.record.job(id).is_some_and(Job::active) {
                let what = situation.kind.name().replace('_', " ");
                problems.push(format!("job '{id}' waits on its {what}: answer, rewind, message, remove it or {ask}"));
            }
        }
        let plans = [ActionKind::AddJobs, ActionKind::AskHuman, ActionKind::Rewind, ActionKind::UpdateJob];
        let phase = situations.iter().any(|s| s.kind.is_phase());
        if phase && !plans.into_iter().any(|kind| decision.has(kind)) {
            problems.push(format!("plan the next jobs (add_jobs), finish, fail, or {ask}"));
        }
        problems
    }

    fn check_action(&self, action: &MetaAction) -> Vec<String> {
        use ActionKind::{AddJobs, Answer, AskHuman, Fail, Message, NeedsHuman, Remove, Rewind, UpdateJob};
        let name = action.kind.name();
        let no_job = action.job_id.as_deref().unwrap_or_default().is_empty();
        let bypass = self.scope.config.bypass();
        let missing = match action.kind {
            UpdateJob | Answer | Message if no_job => Some("job_id is required"),
            Rewind | Remove if action.job_ids.is_empty() => Some("job_ids is required"),
            AddJobs if action.jobs.is_empty() => Some("jobs is empty"),
            Answer | Message | AskHuman | NeedsHuman | Fail if action.text.trim().is_empty() => {
                Some("text is required")
            }
            AskHuman if bypass => return vec![format!("{NOBODY_ANSWERS} in bypass mode; use needs_human instead")],
            NeedsHuman if !bypass => Some("only valid in bypass mode"),
            _ => None,
        };
        if let Some(problem) = missing {
            return vec![format!("{name}: {problem}")];
        }
        let known = |id: &String| self.record.job(id).is_some_and(Job::active);
        let unknown = action.targets().filter(|id| !known(id));
        let mut problems: Vec<String> =
            unknown.map(|id| format!("{name}: job '{id}' does not exist or was removed")).collect();
        if action.kind == UpdateJob {
            let fixed: Vec<&String> = action.changes.keys().filter(|k| !UPDATABLE.contains(&k.as_str())).collect();
            if !fixed.is_empty() {
                problems.push(format!("update_job: cannot change {} (allowed: {})", list(fixed), list(UPDATABLE)));
            }
            let job = action.job_id.as_deref().and_then(|id| self.record.job(id));
            if let Some(job) = job.filter(|j| j.status == JobStatus::Running) {
                problems.push(format!("update_job: '{}' is running; rewind or remove it first", job.id));
            }
        }
        problems
    }

    /// Carry a decision out. The error is a problem [`Self::check`] finds, too.
    pub fn apply(
        &mut self,
        decision: &MetaDecision,
        situations: &[Situation],
        created_by: CreatedBy,
    ) -> Result<(), String> {
        if kind_of(decision, situations, &self.record.jobs) == Some(DecisionKind::Rearrange) {
            self.record.rearrangements += 1;
        }
        self.perform(decision, created_by)?;
        if self.record.status == DynamicStatus::Planning && !self.record.jobs.is_empty() {
            self.record.status = DynamicStatus::Running;
        }
        Ok(())
    }

    fn perform(&mut self, decision: &MetaDecision, created_by: CreatedBy) -> Result<(), String> {
        for action in &decision.actions {
            let job = action.job_id.as_deref().unwrap_or_default();
            match action.kind {
                ActionKind::AddJobs => self.add_jobs(&action.jobs, created_by)?,
                ActionKind::UpdateJob => self.update_job(job, &action.changes)?,
                ActionKind::Rewind => self.rewind(&action.job_ids, &action.text),
                ActionKind::Remove => self.remove(&action.job_ids, &action.text),
                ActionKind::Answer => self.answer(job, &action.text, "meta", None),
                ActionKind::Message => self.message(job, action),
                ActionKind::AskHuman => self.ask_human(action),
                ActionKind::NeedsHuman => {
                    self.stuck(&action.text, None, &[]);
                    return Ok(());
                }
                ActionKind::Finish => self.finish(&action.text),
                ActionKind::Fail => self.fail(&action.text),
            }
        }
        Ok(())
    }

    fn add_jobs(&mut self, jobs: &[JobSpec], created_by: CreatedBy) -> Result<(), String> {
        let problems = checks::jobs(jobs, &self.scope.config, &self.record.jobs);
        if !problems.is_empty() {
            return Err(format!("add_jobs: {}", problems.join("; ")));
        }
        for spec in jobs {
            self.record.log("job_added", Some(&spec.id), &format!("{} → {}", spec.category, spec.agent_id));
            let mut job = Job::new(spec.clone(), created_by);
            for failure in self.failures(spec.category) {
                job.note("system", &failure);
            }
            self.record.jobs.push(job);
        }
        Ok(())
    }

    /// Why jobs of this kind were given up. A new one may be there instead of
    /// them, and its brief need not say what to avoid.
    fn failures(&self, category: JobCategory) -> Vec<String> {
        let given_up = |job: &&Job| {
            job.category == category
                && matches!(job.status, JobStatus::Waiting | JobStatus::Failed | JobStatus::Removed)
        };
        let failure = |job: &Job| {
            let last = job.last().filter(|a| a.status == AttemptStatus::Failed && a.usage_limit.is_none())?;
            Some(format!("Job {}, given up before yours, failed: {}", job.id, shorten(last.error.as_deref()?, 1000)))
        };
        self.record.jobs.iter().filter(given_up).filter_map(failure).collect()
    }

    fn update_job(&mut self, job_id: &str, changes: &Object) -> Result<(), String> {
        let job = self.record.job_mut(job_id).ok_or_else(|| format!("job '{job_id}' does not exist"))?;
        let mut spec = json!(job.spec);
        if let Value::Object(fields) = &mut spec {
            fields.extend(changes.clone());
        }
        job.spec = serde_json::from_value(spec).map_err(|e| format!("update_job: '{job_id}': {e}"))?;
        if changes.contains_key("agent_id") && job.is_waiting_for_quota() {
            // It waited for the quota of another agent.
            job.resume_at = None;
            job.pending_reason = Some(AttemptReason::Rewind);
        }
        let idle = [JobStatus::Finished, JobStatus::Failed, JobStatus::Skipped, JobStatus::Waiting];
        if idle.contains(&job.status) {
            job.status = JobStatus::Pending;
            job.pending_reason = job.pending_reason.or(Some(AttemptReason::Rewind));
        }
        let changed: Vec<&str> = changes.keys().map(String::as_str).collect();
        self.record.log("job_updated", Some(job_id), &changed.join(", "));
        Ok(())
    }

    fn rewind(&mut self, job_ids: &[String], text: &str) {
        for id in job_ids {
            self.reset(id, AttemptReason::Rewind);
            self.note(id, "meta", if text.is_empty() { "Do this part again." } else { text });
        }
        for id in job_ids {
            self.redo_dependents(id, job_ids, &format!("Upstream job {id} is being redone: {text}"));
        }
        self.record.log("rewind", Some(&job_ids.join(",")), text);
    }

    fn remove(&mut self, job_ids: &[String], text: &str) {
        for id in job_ids {
            self.drop_job(id, &format!("Removed: {text}"));
        }
        self.record.log("removed", Some(&job_ids.join(",")), text);
    }

    fn drop_job(&mut self, job_id: &str, note: &str) {
        self.stop(job_id);
        self.set_status(job_id, JobStatus::Removed);
        self.note(job_id, "meta", note);
    }

    fn message(&mut self, job_id: &str, action: &MetaAction) {
        let text = &action.text;
        self.note(job_id, "meta", text);
        self.record.log("message", Some(job_id), text);
        let Some(job) = self.record.job(job_id) else { return };
        match job.status {
            JobStatus::Running if action.restart => self.reset(job_id, AttemptReason::Restart),
            // The agent waits for an answer right now: this is it.
            JobStatus::Running if self.live.contains(job_id) => self.deliver(job_id, text),
            JobStatus::Running => {
                let child = job.last().and_then(|a| a.child_run_id.clone());
                let letter =
                    |child_run_id| Letter::Message { child_run_id, text: text.clone(), urgent: action.interrupt };
                self.orders.letters.extend(child.map(letter));
            }
            JobStatus::Waiting => self.queue(job_id, AttemptReason::Message),
            _ => {}
        }
    }

    fn ask_human(&mut self, action: &MetaAction) {
        let payload = [("question".to_owned(), json!(action.text)), ("job_id".to_owned(), json!(action.job_id))];
        let question = Decision::new(DecisionKind::Question, &action.text, payload.into_iter().collect());
        self.record.decisions.push(question);
        self.record.log("ask_human", action.job_id.as_deref(), &action.text);
    }

    fn finish(&mut self, text: &str) {
        for id in self.ids(|j| j.active() && j.status != JobStatus::Finished) {
            self.drop_job(&id, "Dropped: the work finished without it.");
        }
        self.record.finished = true;
        self.record.summary = (!text.is_empty()).then(|| text.to_owned());
        self.record.log("finish", None, text);
    }
}
