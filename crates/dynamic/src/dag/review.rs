//! Coders and validators: a `fail` verdict sends the work back without asking
//! the meta-agent, within a budget and only while the coder makes progress.

use carrier_core::json;
use std::collections::{BTreeMap, BTreeSet};

use super::Dag;
use crate::checks::list;
use crate::config::JobCategory;
use crate::outcome::JobOutcome;
use crate::record::{AttemptReason, AttemptStatus, Job, JobStatus, Rejection};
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

    /// A validator turned the work down. Its answer is held until the others
    /// that look at the same work have theirs: see [`Self::settle_reviews`].
    pub(super) fn turned_down(&mut self, validator: &str, n: u32, feedback: &str, handback: &[String]) {
        // Not finished, so that nothing starts that waits for its answer.
        self.set_status(validator, JobStatus::Waiting);
        self.record.rejections.retain(|r| r.validator != validator);
        let (validator, feedback, handback) = (validator.to_owned(), feedback.to_owned(), handback.to_vec());
        self.record.rejections.push(Rejection { validator, attempt: n, feedback, handback });
    }

    /// Send work back once every validator of it has answered, with all they
    /// found, so that the coder does not repair it once for each of them.
    pub(crate) fn settle_reviews(&mut self) {
        if self.failed() || self.record.finished {
            return;
        }
        let held = std::mem::take(&mut self.record.rejections);
        // Whoever started a validator again wants another answer.
        let stands = |r: &Rejection| {
            let job = self.record.job(&r.validator);
            job.is_some_and(|j| j.status == JobStatus::Waiting && j.last().is_some_and(|a| a.n == r.attempt))
        };
        let held: Vec<Rejection> = held.into_iter().filter(stands).collect();
        let (waiting, ready): (Vec<_>, Vec<_>) = held.into_iter().partition(|r| self.others_still_look(r));
        self.record.rejections = waiting;
        if ready.is_empty() {
            return;
        }
        for rejection in &ready {
            let last = self.record.job(&rejection.validator).and_then(Job::last);
            if last.is_some_and(|a| a.status == AttemptStatus::Finished) {
                self.set_status(&rejection.validator, JobStatus::Finished);
            }
        }
        self.hand_back(ready);
    }

    /// Whether another validator of the same work is going to answer.
    fn others_still_look(&self, rejection: &Rejection) -> bool {
        let after = self.dependents(&rejection.validator);
        let targets = self.handback_targets(&rejection.validator, &rejection.handback);
        let built_on: Vec<String> = targets.iter().flat_map(|target| self.dependents(target)).collect();
        self.record.active_jobs().any(|job| {
            job.category == JobCategory::Validation
                && job.id != rejection.validator
                && !after.contains(&job.id)
                && (targets.is_empty() || built_on.contains(&job.id))
                && self.will_answer(job)
        })
    }

    /// Whether the job works or starts without anybody's help, also when it has
    /// to wait for quota first. One that waits for an answer may never go on:
    /// nobody waits for it.
    fn will_answer(&self, job: &Job) -> bool {
        let settles = |id: &String| {
            self.record.job(id).is_some_and(|dep| match dep.status {
                JobStatus::Finished | JobStatus::Skipped => true,
                // What it asked its helper, or a validator before it.
                _ => matches!(dep.category, JobCategory::Planning | JobCategory::Validation) && self.will_answer(dep),
            })
        };
        match job.status {
            JobStatus::Running => !self.live.contains(&job.id),
            JobStatus::Pending => job.depends_on.iter().all(settles),
            _ => false,
        }
    }

    /// Send the work back to the jobs the validators name, else to the
    /// execution jobs they depend on.
    fn hand_back(&mut self, rejections: Vec<Rejection>) {
        let addressed = rejections.into_iter().map(|r| (self.handback_targets(&r.validator, &r.handback), r));
        let (lost, sent): (Vec<_>, Vec<_>) = addressed.partition(|(targets, _)| targets.is_empty());
        if !lost.is_empty() {
            let lost: Vec<Rejection> = lost.into_iter().map(|(_, rejection)| rejection).collect();
            for rejection in &lost {
                let detail =
                    format!("verdict-fail but no execution targets found; handback_to={}", list(&rejection.handback));
                self.record.log("handback_no_targets", Some(&rejection.validator), &detail);
            }
            self.turn_to_others(&lost, |who, feedback| {
                format!(
                    "Validator {who} returned verdict:fail but no execution targets were found (handback_to was \
                     empty and the validator has no execution dependencies). Last feedback:\n{feedback}"
                )
            });
            if self.record.finished {
                return;
            }
        }
        let budget = self.scope.config.limits.max_review_rounds;
        // Counted per coder, so that two validators do not double its budget.
        let mut rounds: BTreeMap<String, u32> = BTreeMap::new();
        for target in sent.iter().flat_map(|(targets, _)| targets) {
            let round = self.record.review_rounds.get(target).copied().unwrap_or_default() + 1;
            rounds.insert(target.clone(), round);
        }
        let (over, sent): (Vec<_>, Vec<_>) =
            sent.into_iter().partition(|(targets, _)| targets.iter().any(|t| rounds[t] > budget));
        if !over.is_empty() {
            let spent = list(rounds.iter().filter(|(_, round)| **round > budget).map(|(id, _)| id));
            let over: Vec<Rejection> = over.into_iter().map(|(_, rejection)| rejection).collect();
            for rejection in &over {
                let detail = format!("over_budget={spent} budget={budget}");
                self.record.log("review_rounds_exhausted", Some(&rejection.validator), &detail);
            }
            let bypass = self.scope.config.bypass();
            self.turn_to_others(&over, |who, feedback| {
                if bypass {
                    format!(
                        "Execution job(s) {spent} have exhausted {budget} review round(s) with validator {who}. Last \
                         feedback:\n{feedback}"
                    )
                } else {
                    format!("review budget exhausted after {budget} round(s): {feedback}")
                }
            });
            if self.record.finished {
                return;
            }
        }
        self.rework(&sent, &rounds, budget);
    }

    /// Rules cannot go on with these answers. In bypass that ends the step,
    /// with one question for all of them.
    fn turn_to_others(&mut self, rejections: &[Rejection], problem: impl Fn(&str, &str) -> String) {
        if self.scope.config.bypass() {
            let names: Vec<String> = rejections.iter().map(|r| format!("'{}'", r.validator)).collect();
            let question = problem(&names.join(", "), &together(rejections));
            return self.stuck_in_review(&question, rejections);
        }
        for rejection in rejections {
            let problem = problem(&format!("'{}'", rejection.validator), &rejection.feedback);
            self.give_up_on(&rejection.validator, rejection.attempt, &problem);
        }
    }

    /// Another try costs a person's yes, and starts the count again.
    fn stuck_in_review(&mut self, question: &str, rejections: &[Rejection]) {
        let more = json!({
            "do_first": "",
            "solution": "Let the agents try again with this feedback, and with what you add.",
            "then": "The validators check the result again.",
        });
        let validators: Vec<String> = rejections.iter().map(|r| r.validator.clone()).collect();
        let open = self.record.decisions.len();
        self.stuck(question, self.scope.config.ask_when_stuck.then_some(more), &validators);
        if let Some(asked) = self.record.decisions.get_mut(open) {
            asked.payload.insert("rejections".into(), json!(rejections));
        }
    }

    /// Send the work back once more, as a person agreed to. `false`: there is
    /// nobody to send it to.
    pub(super) fn review_again(&mut self, rejections: Vec<Rejection>, reason: Option<&str>) -> bool {
        let mut sent = false;
        for rejection in rejections {
            let targets = self.handback_targets(&rejection.validator, &rejection.handback);
            if targets.is_empty() {
                continue;
            }
            sent = true;
            for target in &targets {
                self.record.review_rounds.remove(target);
                if let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) {
                    self.note(target, "human", reason);
                }
            }
            self.record.rejections.push(rejection);
        }
        sent
    }

    fn rework(&mut self, sent: &[(Vec<String>, Rejection)], rounds: &BTreeMap<String, u32>, budget: u32) {
        let targets: BTreeSet<&String> = sent.iter().flat_map(|(targets, _)| targets).collect();
        for &target in &targets {
            self.record.review_rounds.insert(target.clone(), rounds[target]);
            self.reset(target, AttemptReason::Rewind);
        }
        for (targets, Rejection { validator, feedback, .. }) in sent {
            let counts: Vec<String> = targets.iter().map(|id| format!("{id}={}", rounds[id])).collect();
            let detail =
                format!("rounds [{}] budget={budget}: routing feedback to {}", counts.join(", "), list(targets));
            self.record.log("handback", Some(validator), &detail);
            for target in targets {
                if let Some(sha) = self.record.job_head_sha.get(target).cloned() {
                    self.record.validator_last_sha.insert(validator.clone(), sha);
                }
                let round = rounds[target];
                self.note(target, format!("validator:{validator}"), &format!("round {round}/{budget}: {feedback}"));
            }
        }
        // Everything else built on that work is out of date, a `pass` of
        // another validator included.
        let validators = sent.iter().map(|(_, rejection)| &rejection.validator);
        let handled: Vec<String> = targets.iter().copied().chain(validators).cloned().collect();
        for (targets, Rejection { feedback, .. }) in sent {
            for target in targets {
                let round = rounds[target];
                let note = format!(
                    "Upstream job '{target}' is being redone (round {round}/{budget}): {}",
                    clip(feedback, 200)
                );
                self.redo_dependents(target, &handled, &note);
            }
        }
        for (targets, Rejection { validator, .. }) in sent {
            let round = targets.iter().map(|target| rounds[target]).max().unwrap_or_default();
            self.reset(validator, AttemptReason::UpstreamChanged);
            let note = format!("Rewound to validate again after coder feedback (round {round}/{budget}).");
            self.note(validator, "system", &note);
            if let Some(job) = self.record.job_mut(validator) {
                let missing: Vec<String> =
                    targets.iter().filter(|t| !job.spec.depends_on.contains(t)).cloned().collect();
                job.spec.depends_on.extend(missing);
            }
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

/// What all of them found.
fn together(rejections: &[Rejection]) -> String {
    match rejections {
        [one] => one.feedback.clone(),
        all => {
            let parts: Vec<String> = all.iter().map(|r| format!("[{}] {}", r.validator, r.feedback)).collect();
            parts.join("\n\n")
        }
    }
}
