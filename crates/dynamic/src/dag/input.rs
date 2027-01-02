//! What a job's agent is told.

use carrier_core::{json, Object, Value};

use super::Dag;
use crate::config::JobCategory;
use crate::record::{AttemptReason, Job, JobAttempt, JobStatus};
use crate::text::bounded;

const STUCK: &str = "proposed_solution";

const WHEN_STUCK: &str = "\n\nIf only a person can remove what stops you (`needs_human`), return `proposed_solution`, too, \
    whenever you know how to go on: {\"do_first\": what they have to do themselves before, empty if nothing, \
    \"solution\": what you would do then, exact enough to agree to, \"then\": how it is checked}. They answer with yes or \
    no. Never propose to weaken a check, a permission or a rule without saying so.";

/// Fields an agent is asked to return.
pub(crate) fn output_fields(job: &Job, wants_solution: bool) -> impl Iterator<Item = &'static str> {
    let fields: &'static [&'static str] = match job.category {
        JobCategory::Planning => &["summary", "plan", "delegate"],
        JobCategory::Execution => {
            &["summary", "branch", "head_sha", "artifacts", "delegate", "outside_change", "proposed_change"]
        }
        JobCategory::Validation => &["verdict", "feedback", "handback_to", "summary"],
        JobCategory::Integration => &["summary", "branch", "head_sha", "conflicts", "delegate"],
    };
    // A validator may only ask when somebody is there to answer it.
    let asks = (job.category == JobCategory::Validation && job.helper.is_some()).then_some("delegate");
    fields.iter().copied().chain(wants_solution.then_some(STUCK)).chain(asks)
}

/// Fields it must return. The others stay optional: an agent must not make up
/// a `delegate` just to fill every field, since that stops its job.
pub(crate) fn required_fields(category: JobCategory) -> &'static [&'static str] {
    match category {
        JobCategory::Validation => &["verdict"],
        JobCategory::Planning | JobCategory::Execution | JobCategory::Integration => &[],
    }
}

fn instructions(category: JobCategory) -> &'static str {
    match category {
        JobCategory::Planning => {
            "You are a planning job in a multi-agent workflow: gather information, research or design; do not \
             implement. Return `summary` and `plan` (your findings, or a concrete breakdown: parts of the work, \
             what each part may change, dependencies between parts, how to verify). If you need information \
             another agent should gather, return `delegate` with a precise request instead of guessing."
        }
        JobCategory::Execution => {
            "You are an execution job in a multi-agent workflow. Do the work in your brief and only that: change \
             only what your `owns` list names; other jobs work on the rest in parallel. Return `summary` (what \
             you changed and how you checked it), plus `branch` and `head_sha` (the commit SHA you pushed) if you \
             pushed code, and `artifacts` (paths/URLs of files you produced). If you are blocked on missing \
             information, return `delegate` with a precise request. Do not use `delegate` to ask for a review or \
             test of finished work: the jobs that depend on yours (validation included) start on their own once \
             you finish. If no commit of yours can solve the problem (the failing check fails on the base branch, \
             too, or because of something outside this change), do not push: return `outside_change` with the \
             reason and what you saw that proves it. That ends the workflow, so never use it for work that is \
             merely hard. If files have to change that you are not allowed to push, push the rest and return \
             `proposed_change`: {\"reason\": why, \"edits\": [{\"path\", \"find\": text that is in the file exactly \
             once, \"replace\", \"all\": true to replace every occurrence}]}. That ends your part: others decide about \
             the edits, so they must be complete and exact."
        }
        JobCategory::Validation => {
            "You are a validation job in a multi-agent workflow. Check the upstream jobs' results against the \
             request. Return `verdict`: \"pass\" or \"fail\". On fail return `feedback` (exactly what is wrong \
             and what must change) and `handback_to` (the job ids you believe must redo their part)."
        }
        JobCategory::Integration => {
            "You are the integration job in a multi-agent workflow. Combine the upstream jobs' results into one \
             (e.g. merge their branches into the integration branch, or assemble their files). Do not rewrite \
             their work. Return `summary`, the integrated `branch` or artifacts, and `conflicts` listing anything \
             you could not combine and which job owns it."
        }
    }
}

const MAY_ASK: &str = "\n\nIf you need information you cannot reach yourself, return `delegate` with one precise request, \
    and `verdict`: \"fail\" for now. Somebody looks it up, then you are started again with the answer in `upstream` or a \
    note that nobody could find it, and decide. You can ask once, so ask for everything you need.";

const REWORK: &str = "\n\nYou are reworking a previous submission. Continue from the branch's current state, address \
    the findings in your feedback, push your changes, and report the new commit SHA as `head_sha` in your output \
    (required: a rework without a new `head_sha` is escalated to a human). Only when no commit of yours can help, \
    return `outside_change` with the reason instead; `proposed_change` for files you may not push still works.";

impl Dag<'_> {
    /// The input of `attempt`, which is not part of the record yet.
    pub(super) fn job_input(&self, job_id: &str, attempt: &JobAttempt) -> Object {
        let Some(job) = self.record.job(job_id) else { return Object::new() };
        let mut input = Object::new();
        let mut add = |key: &str, value: Value| {
            input.insert(key.to_owned(), value);
        };
        let rework = job.category == JobCategory::Execution && attempt.reason == AttemptReason::Rewind;
        add("request", json!(self.scope.request));
        add("task", json!(job.prompt));
        add(
            "job",
            json!({
                "id": job.id, "category": job.category, "title": job.title, "attempt": attempt.n, "owns": job.owns,
            }),
        );
        let extra = match (rework, job.category == JobCategory::Validation && job.may_ask_helper()) {
            (true, _) => REWORK,
            (_, true) => MAY_ASK,
            _ => "",
        };
        let when_stuck = if self.scope.wants_solution { WHEN_STUCK } else { "" };
        add("instructions", (instructions(job.category).to_owned() + when_stuck + extra).into());
        if let Some(context) = self.scope.contexts.get(job_id) {
            add("context", json!(context));
        }
        let upstream: Object = job
            .depends_on
            .iter()
            .filter_map(|id| self.record.job(id))
            .filter_map(|dep| {
                if dep.optional && dep.status == JobStatus::Skipped {
                    // What it said about earlier work would be out of date.
                    let result = json!({
                        "agent": dep.agent_id, "category": dep.category, "title": dep.title, "output": null,
                        "missing": "This job failed and gave no result. Do your work without it and say so.",
                    });
                    return Some((dep.id.clone(), result));
                }
                let output = bounded(json!(dep.output()?), 12_000);
                let result = json!({
                    "agent": dep.agent_id, "category": dep.category, "title": dep.title, "output": output,
                });
                Some((dep.id.clone(), result))
            })
            .collect();
        if !upstream.is_empty() {
            add("upstream", upstream.into());
        }
        if let Some(feedback) = &attempt.feedback {
            add("feedback", json!(feedback));
        }
        if !job.notes.is_empty() {
            // All of them: being sent back again does not undo the first reason.
            let latest = &job.notes[job.notes.len().saturating_sub(20)..];
            let notes: Vec<String> = latest.iter().map(|n| format!("[{}] {}", n.source, n.text)).collect();
            add("notes", json!(notes));
        }
        if let Some(previous) = job.attempts.iter().rev().find(|a| a.output.is_some() || a.error.is_some()) {
            let previous = json!({ "output": previous.output, "error": previous.error });
            add("previous_attempt", bounded(previous, 6000));
        }
        let sources: Vec<_> = job.datasources.iter().filter_map(|id| self.scope.config.datasource(id)).collect();
        if !sources.is_empty() {
            add("datasources", json!(sources));
        }
        let workspace = self.workspace(job);
        if !workspace.is_empty() {
            add("workspace", workspace.into());
        }
        input
    }

    /// Where the job works: branches and shared directories.
    fn workspace(&self, job: &Job) -> Object {
        let mut workspace = Object::new();
        let mut add = |key: &str, value: Value| {
            workspace.insert(key.to_owned(), value);
        };
        if let Some(repo) = &self.scope.config.repo {
            let integration = format!("carrier/{}", crate::text::clip(&self.scope.run_id, 8));
            add("repo", json!(repo.url));
            add("integration_branch", json!(integration));
            add("base_branch", json!(repo.base_branch));
            if job.category == JobCategory::Execution {
                let branch = format!("{integration}/{}", job.id);
                add("job_branch", json!(branch));
                let git = format!(
                    "Branch {branch} from {integration} if it exists, else from {}. Commit and push your branch; \
                     report it as `branch`.",
                    repo.base_branch
                );
                add("git", json!(git));
            }
            if !repo.verify.is_empty() {
                add("verify", json!(repo.verify));
            }
        }
        if let Some(volume) = &self.scope.config.shared_volume {
            let mount = volume.mount_point.trim_end_matches('/');
            add("shared_volume", json!(mount));
            add("output_dir", json!(format!("{mount}/jobs/{}/out", job.id)));
            let rules = format!(
                "Read inputs anywhere under {mount}; write only under {mount}/jobs/{}/. Report produced files as \
                 `artifacts`.",
                job.id
            );
            add("volume_rules", json!(rules));
        }
        workspace
    }
}
