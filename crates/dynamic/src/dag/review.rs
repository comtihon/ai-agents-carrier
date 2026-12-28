//! Coders and validators: a `fail` verdict sends the work back without asking
//! the meta-agent, within a budget and only while the coder makes progress.

use super::Dag;
use crate::checks::list;
use crate::config::JobCategory;
use crate::outcome::JobOutcome;
use crate::record::{AttemptReason, Job, JobStatus};
use crate::text::{clip, shorten};

impl Dag<'_> {
    /// End the step: nothing the jobs could change solves the problem. That is
    /// neither a failure nor a question about the work.
    fn blocked_by_repository(&mut self, job_id: &str, why: &str) {
        self.record.blocked_by_repository = Some(shorten(why, 4000));
        self.record.log("blocked_by_repository", Some(job_id), why);
        self.close();
    }

    /// Whether the job needs changes in files it may not push. That ends the
    /// step: the work is not complete, so there is nothing to validate, and
    /// whoever may decide about such files is not among the jobs.
    pub(super) fn proposes_change(&mut self, job_id: &str, outcome: &JobOutcome) -> bool {
        let change = match outcome.proposed_change() {
            Ok(None) => return false,
            Ok(Some(change)) => change,
            Err(why) => {
                self.record.log("proposed_change_ignored", Some(job_id), &why);
                return false;
            }
        };
        self.record.log("proposed_change", Some(job_id), clip(&change.to_string(), 500));
        if let Some(sha) = outcome.text("head_sha") {
            self.record.job_head_sha.insert(job_id.to_owned(), sha);
        }
        self.record.proposed_change = Some(change);
        self.close();
        true
    }

    /// Whether the job says that only the repository can be fixed, and pushed
    /// nothing. With a new commit there is something to validate after all. One
    /// the request names is not new: jobs repeat what they were told.
    pub(super) fn finds_the_repository_broken(&mut self, job_id: &str, outcome: &JobOutcome) -> bool {
        let Some(why) = outcome.outside_change() else { return false };
        let before = self.record.job_head_sha.get(job_id);
        let is_old = |sha: String| before == Some(&sha) || (sha.len() >= 7 && self.scope.request.contains(&sha));
        if outcome.text("head_sha").is_none_or(is_old) {
            self.blocked_by_repository(job_id, &why);
            return true;
        }
        self.record.log("outside_change_ignored", Some(job_id), &format!("a new commit was pushed: {why}"));
        false
    }

    /// Note the commit of an execution job. One that was sent back and pushed
    /// nothing new may be right: the validator can have been wrong, or a check
    /// that failed passes now. So the validator decides again, knowing what the
    /// job says about it. `max_review_rounds` ends it if they never agree.
    pub(super) fn note_commit(&mut self, job_id: &str, n: u32, outcome: &JobOutcome) {
        let sha = outcome.text("head_sha");
        let reason = self.record.job(job_id).and_then(|j| j.attempt(n)).map(|a| a.reason);
        let sent_back = reason == Some(AttemptReason::Rewind);
        let before = match &sha {
            Some(sha) => self.record.job_head_sha.insert(job_id.to_owned(), sha.clone()),
            None => self.record.job_head_sha.get(job_id).cloned(),
        };
        // Without an earlier commit the work may not be in git at all.
        let Some(before) = before.filter(|before| sent_back && sha.as_ref().is_none_or(|sha| sha == before)) else {
            return;
        };
        let what = if sha.is_some() { "pushed no new commit" } else { "reported no head_sha" };
        self.record.log("no_new_commit", Some(job_id), &format!("{what}; the last one is '{before}'"));
        let says = outcome.text("summary").unwrap_or_else(|| "nothing".into());
        let note = format!(
            "Job '{job_id}' got your feedback and {what} (the last one it named is '{before}'). It says: {}\nLook at \
             the branch and its checks as they are now and decide again. Pass if your objection does not hold; \
             otherwise say exactly what has to change.",
            clip(&says, 2000)
        );
        let validates = |j: &Job| {
            j.category == JobCategory::Validation
                && j.status == JobStatus::Pending
                && j.depends_on.iter().any(|dep| dep == job_id)
        };
        for validator in self.ids(validates) {
            self.note(&validator, "system", &note);
        }
    }

    /// Send the work back to the jobs the validator names, else to the
    /// execution jobs it depends on.
    pub(super) fn turned_down(&mut self, validator: &str, n: u32, feedback: &str, handback: &[String]) {
        let targets = self.handback_targets(validator, handback);
        if targets.is_empty() {
            let detail = format!("verdict-fail but no execution targets found; handback_to={}", list(handback));
            self.record.log("handback_no_targets", Some(validator), &detail);
            let problem = format!(
                "Validator '{validator}' returned verdict:fail but no execution targets were found (handback_to was \
                 empty and the validator has no execution dependencies). Last feedback:\n{feedback}"
            );
            return self.escalate(validator, n, &problem);
        }
        let budget = self.scope.config.limits.max_review_rounds;
        // Counted per coder, so that two validators do not double its budget.
        let round = |id: &String| self.record.review_rounds.get(id).copied().unwrap_or_default() + 1;
        let rounds: Vec<(String, u32)> = targets.iter().map(|id| (id.clone(), round(id))).collect();
        let over: Vec<&String> = rounds.iter().filter(|(_, round)| *round > budget).map(|(id, _)| id).collect();
        if !over.is_empty() {
            let over = list(over);
            self.record.log("review_rounds_exhausted", Some(validator), &format!("over_budget={over} budget={budget}"));
            if self.scope.config.bypass() {
                return self.needs_human(&format!(
                    "Execution job(s) {over} have exhausted {budget} review round(s) with validator '{validator}'. \
                     Last feedback:\n{feedback}"
                ));
            }
            let problem = format!("review budget exhausted after {budget} round(s): {feedback}");
            return self.give_up_on(validator, n, &problem);
        }
        let counts: Vec<String> = rounds.iter().map(|(id, round)| format!("{id}={round}")).collect();
        let detail = format!("rounds [{}] budget={budget}: routing feedback to {}", counts.join(", "), list(&targets));
        self.record.log("handback", Some(validator), &detail);
        for (target, round) in &rounds {
            self.record.review_rounds.insert(target.clone(), *round);
            if let Some(sha) = self.record.job_head_sha.get(target).cloned() {
                self.record.validator_last_sha.insert(validator.to_owned(), sha);
            }
            self.reset(target, AttemptReason::Rewind);
            self.note(target, format!("validator:{validator}"), &format!("round {round}/{budget}: {feedback}"));
        }
        // Everything else built on that work is out of date, a `pass` of
        // another validator included.
        let handled: Vec<String> = targets.iter().cloned().chain([validator.to_owned()]).collect();
        for (target, round) in &rounds {
            let note =
                format!("Upstream job '{target}' is being redone (round {round}/{budget}): {}", clip(feedback, 200));
            self.redo_dependents(target, &handled, &note);
        }
        let round = rounds.iter().map(|(_, round)| *round).max().unwrap_or_default();
        self.reset(validator, AttemptReason::UpstreamChanged);
        let note = format!("Rewound to validate again after coder feedback (round {round}/{budget}).");
        self.note(validator, "system", &note);
        if let Some(job) = self.record.job_mut(validator) {
            let missing: Vec<String> = targets.into_iter().filter(|t| !job.spec.depends_on.contains(t)).collect();
            job.spec.depends_on.extend(missing);
        }
    }

    fn handback_targets(&self, validator: &str, handback: &[String]) -> Vec<String> {
        // Work after the validator cannot be what it checked.
        let after = self.dependents(validator);
        let possible = |id: &&String| *id != validator && !after.contains(id);
        let active = |id: &&String| self.record.job(id).is_some_and(|j| j.active());
        let mut named: Vec<String> = Vec::new();
        for id in handback.iter().filter(possible).filter(active) {
            if !named.contains(id) {
                named.push(id.clone());
            }
        }
        if !named.is_empty() {
            return named;
        }
        let executes = |id: &&String| self.record.job(id).is_some_and(|j| j.category == JobCategory::Execution);
        let checked = self.record.job(validator).map(|j| j.depends_on.as_slice()).unwrap_or_default();
        checked.iter().filter(possible).filter(active).filter(executes).cloned().collect()
    }
}
