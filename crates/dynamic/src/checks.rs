//! Rules every plan must keep, whoever wrote it.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::json;
use carrier_expr::python_str;

use crate::config::{DynamicConfig, JobCategory, JobSpec};
use crate::record::Job;

/// `['a', 'b']`: the form lists have in messages.
pub(crate) fn list<T: AsRef<str>>(items: impl IntoIterator<Item = T>) -> String {
    let items: Vec<String> = items.into_iter().map(|item| item.as_ref().to_owned()).collect();
    python_str(&json!(items))
}

/// A job id is part of branch names and paths.
const ID_RULE: &str = "^[a-z][a-z0-9_-]{0,47}$";

fn valid_id(id: &str) -> bool {
    id.len() <= 48
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Every problem with adding `proposed` to `existing`, which includes removed
/// jobs: their ids stay taken.
pub(crate) fn jobs(proposed: &[JobSpec], config: &DynamicConfig, existing: &[Job]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut taken: BTreeSet<&str> = existing.iter().map(|j| j.id.as_str()).collect();
    for job in proposed {
        if !valid_id(&job.id) {
            problems.push(format!("job id '{}' must match {ID_RULE}", job.id));
        }
        if !taken.insert(&job.id) {
            problems.push(format!("job id '{}' is already used", job.id));
        }
        problems.extend(assignment(&job.id, job.category, &job.agent_id, &job.datasources, config));
        if let Some(helper) = job.helper.as_deref().filter(|helper| !helper.is_empty()) {
            if !config.agent(helper).is_some_and(|agent| agent.may_fill(JobCategory::Planning)) {
                problems.push(format!("job '{}': helper '{helper}' is not in the pool for planning jobs", job.id));
            }
        }
        if job.prompt.trim().is_empty() {
            problems.push(format!("job '{}': prompt is empty", job.id));
        }
    }
    let active = || existing.iter().filter(|j| j.active());
    let known: BTreeSet<&str> = active().map(|j| j.id.as_str()).chain(proposed.iter().map(|j| j.id.as_str())).collect();
    for job in proposed {
        for dep in &job.depends_on {
            if *dep == job.id {
                problems.push(format!("job '{}' depends on itself", job.id));
            } else if !known.contains(dep.as_str()) {
                problems.push(format!("job '{}' depends on unknown or removed job '{dep}'", job.id));
            }
        }
    }
    let edges = active().map(|j| (&j.id, &j.depends_on)).chain(proposed.iter().map(|j| (&j.id, &j.depends_on)));
    problems.extend(cycle(edges));
    let categories = || active().map(|j| j.category).chain(proposed.iter().map(|j| j.category));
    problems.extend(maximums(categories, config));
    problems.extend(total(existing.len() + proposed.len(), config));
    problems
}

/// The agent may fill the category, and the step offers every data source.
fn assignment(
    job: &str,
    category: JobCategory,
    agent_id: &str,
    datasources: &[String],
    config: &DynamicConfig,
) -> Vec<String> {
    let mut problems = Vec::new();
    match config.agent(agent_id) {
        None => problems.push(format!("job '{job}': agent '{agent_id}' is not in the pool")),
        Some(agent) if !agent.may_fill(category) => {
            let categories = list(agent.categories.iter().map(|c| c.name()));
            problems.push(format!("job '{job}': agent '{agent_id}' may only fill {categories}"));
        }
        Some(_) => {}
    }
    let unknown = datasources.iter().filter(|id| config.datasource(id).is_none());
    problems.extend(unknown.map(|id| format!("job '{job}': data source '{id}' is not enabled for this step")));
    problems
}

fn cycle<'a>(edges: impl Iterator<Item = (&'a String, &'a Vec<String>)>) -> Option<String> {
    let mut open: BTreeMap<&str, BTreeSet<&str>> =
        edges.map(|(job, deps)| (job.as_str(), deps.iter().map(String::as_str).collect())).collect();
    // Take away jobs that wait for no other job; what cannot be taken is a cycle.
    loop {
        let free: BTreeSet<&str> = {
            let waits = |deps: &BTreeSet<&str>| deps.iter().any(|dep| open.contains_key(dep));
            open.iter().filter(|(_, deps)| !waits(deps)).map(|(job, _)| *job).collect()
        };
        if free.is_empty() {
            break;
        }
        open.retain(|job, _| !free.contains(job));
    }
    (!open.is_empty()).then(|| "depends_on contains a cycle; loop by rewinding, not with cycles".into())
}

fn maximums<I: Iterator<Item = JobCategory>>(categories: impl Fn() -> I, config: &DynamicConfig) -> Vec<String> {
    let over = JobCategory::ALL.into_iter().filter_map(|category| {
        let (count, max) = (categories().filter(|c| *c == category).count(), config.slots.of(category).max);
        (count > max as usize).then(|| format!("too many {category} jobs: {count} > max {max}"))
    });
    over.collect()
}

fn total(count: usize, config: &DynamicConfig) -> Option<String> {
    let max = config.limits.max_total_jobs;
    (count > max as usize).then(|| format!("too many jobs in total: {count} > {max}"))
}

/// Problems of the plan as it stands after it was changed.
pub(crate) fn structure(all: &[Job], config: &DynamicConfig) -> Vec<String> {
    let active: Vec<&Job> = all.iter().filter(|j| j.active()).collect();
    let ids: BTreeSet<&str> = active.iter().map(|j| j.id.as_str()).collect();
    let mut problems = Vec::new();
    for job in &active {
        for dep in job.depends_on.iter().filter(|dep| !ids.contains(dep.as_str())) {
            problems.push(format!(
                "job '{}' depends on '{dep}', which is removed or unknown; rewire it with update_job",
                job.id
            ));
        }
        problems.extend(assignment(&job.id, job.category, &job.agent_id, &job.datasources, config));
    }
    problems.extend(cycle(active.iter().map(|j| (&j.id, &j.depends_on))));
    problems.extend(maximums(|| active.iter().map(|j| j.category), config));
    problems.extend(total(all.len(), config));
    problems
}

/// Categories with fewer jobs than the step asks for.
pub(crate) fn minimums(categories: &[JobCategory], config: &DynamicConfig) -> Vec<String> {
    let under = JobCategory::ALL.into_iter().filter_map(|category| {
        let count = categories.iter().filter(|c| **c == category).count();
        let min = config.slots.of(category).min;
        (count < min as usize).then(|| format!("at least {min} {category} job(s) required, plan has {count}"))
    });
    under.collect()
}
