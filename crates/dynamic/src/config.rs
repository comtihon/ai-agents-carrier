//! The fields of a `dynamic` step.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use carrier_agents::default_agent::DEFAULT_AGENT_ID;
use carrier_agents::setup::access::{check_fallback_app, parse_access, AccessMap};
use carrier_agents::usage::{AgentUse, RuntimeSelection};
use carrier_core::model::AgentAddon;
use carrier_core::selection::role_names;
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::{Condition, Missing};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::checks;
use crate::record::DecisionKind;

/// What a job is for. Decides what its agent is told and asked to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobCategory {
    /// Information gathering, research, design.
    Planning,
    Execution,
    /// Checks other jobs; a `fail` verdict sends them back to work.
    Validation,
    Integration,
}

impl JobCategory {
    pub const ALL: [Self; 4] = [Self::Planning, Self::Execution, Self::Validation, Self::Integration];

    pub fn name(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Execution => "execution",
            Self::Validation => "validation",
            Self::Integration => "integration",
        }
    }
}

impl fmt::Display for JobCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Which decisions of the meta-agent wait for a person, from all to none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Automation {
    Ask,
    #[default]
    Plan,
    Auto,
    /// Nobody is asked anything; what only a person can settle ends the step
    /// as `needs_human`, or waits for them with `ask_when_stuck`.
    Bypass,
}

impl Automation {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Plan => "plan",
            Self::Auto => "auto",
            Self::Bypass => "bypass",
        }
    }

    /// Whether a decision of this kind waits for a person. Answers to agents
    /// never do.
    pub fn asks_about(self, kind: DecisionKind) -> bool {
        match kind {
            DecisionKind::Rearrange => self == Self::Ask,
            DecisionKind::Plan => matches!(self, Self::Ask | Self::Plan),
            DecisionKind::Question | DecisionKind::Escalation => self != Self::Bypass,
            // Opened by rules, not by the meta-agent.
            DecisionKind::Stuck => true,
            DecisionKind::Answer | DecisionKind::Handback | DecisionKind::Delegate => false,
        }
    }
}

/// Whether `when` holds. What cannot be told does not.
fn surely_holds(when: &str, state: &Object) -> bool {
    Condition::parse(when).is_ok_and(|when| when.try_eval(state, Missing::Fallback).unwrap_or(false))
}

/// An agent the meta-agent may give jobs to.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PoolAgent {
    pub agent_id: String,
    /// Take an agent that has one of these roles, the best first. `agent_id`
    /// then names the place for the plan and is the agent to use when nobody
    /// has the role; without it the place is called like the first role.
    #[serde(deserialize_with = "role_names")]
    pub role: Vec<String>,
    /// The place may stay empty when nobody has the role.
    pub optional: bool,
    /// Of an optional place: it stays empty unless this holds for the state.
    pub when: Option<String>,
    /// The agent the author named next to `role`.
    #[serde(skip)]
    pub fallback: Option<String>,
    /// Jobs it may do at a time.
    #[serde(deserialize_with = "count")]
    pub max_instances: Option<u32>,
    /// Empty = any category.
    pub categories: Vec<JobCategory>,
    #[serde(deserialize_with = "RuntimeSelection::lenient")]
    pub runtime: RuntimeSelection,
    pub addons: Vec<AgentAddon>,
    /// Narrows the agent's MCP servers on top of the step's `mcp_access`.
    pub mcp_access: Object,
    /// Repositories (`owner/name`) this place works with instead of the step's.
    /// `None` = the step's. An entry may be one template that names a list.
    pub github_repositories: Option<Vec<String>>,
}

impl PoolAgent {
    /// Whether nobody may take the place now. What cannot be told is no
    /// permission.
    pub(crate) fn is_closed(&self, state: &Object) -> bool {
        !self.when.as_ref().is_none_or(|when| surely_holds(when, state))
    }

    /// Carrier's own agent as it is offered when the author did not list it.
    pub fn fallback(runtime: RuntimeSelection) -> Self {
        Self { agent_id: DEFAULT_AGENT_ID.into(), max_instances: Some(2), runtime, ..Self::default() }
    }

    pub fn instances(&self) -> u32 {
        self.max_instances.unwrap_or(1)
    }

    pub fn may_fill(&self, category: JobCategory) -> bool {
        self.categories.is_empty() || self.categories.contains(&category)
    }

    pub fn usage(&self) -> AgentUse {
        AgentUse { runtime: self.runtime.clone(), addons: Some(self.addons.clone()), ..AgentUse::default() }
    }
}

/// A data source the meta-agent may hand to jobs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepDatasource {
    pub source_id: String,
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default)]
    pub description: String,
}

/// How many jobs of a category a plan has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct JobSlot {
    pub min: u32,
    pub max: u32,
}

impl Default for JobSlot {
    fn default() -> Self {
        Self { min: 0, max: 5 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobSlots {
    pub planning: JobSlot,
    pub execution: JobSlot,
    pub validation: JobSlot,
    pub integration: JobSlot,
}

impl Default for JobSlots {
    fn default() -> Self {
        let up_to = |max| JobSlot { min: 0, max };
        Self { planning: up_to(5), execution: up_to(8), validation: up_to(4), integration: up_to(1) }
    }
}

impl JobSlots {
    pub fn of(&self, category: JobCategory) -> JobSlot {
        match category {
            JobCategory::Planning => self.planning,
            JobCategory::Execution => self.execution,
            JobCategory::Validation => self.validation,
            JobCategory::Integration => self.integration,
        }
    }
}

/// The budgets that bound a run; every loop of the step spends one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Limits {
    #[serde(deserialize_with = "number")]
    pub max_total_jobs: u32,
    /// Automatic retries of a job whose attempt failed.
    #[serde(alias = "max_handbacks", deserialize_with = "number")]
    pub max_retries: u32,
    /// Decisions that change the plan in reaction to an event.
    #[serde(deserialize_with = "number")]
    pub max_rearrangements: u32,
    /// How often a person may reject a decision before the step fails.
    #[serde(deserialize_with = "number")]
    pub max_replans: u32,
    #[serde(deserialize_with = "number")]
    pub max_parallel: u32,
    /// How often a validator may send a job back to work.
    #[serde(deserialize_with = "number")]
    pub max_review_rounds: u32,
    /// Tokens, input and output, that may be used for the same pull request
    /// (or by the run, when no pull request started it). `None` = no limit.
    #[serde(deserialize_with = "budget")]
    pub token_budget: Option<u64>,
    /// A person may allow more when the budget is used up, with `ask_when_stuck`
    /// or without. The step waits for their answer.
    pub ask_for_tokens: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_total_jobs: 30,
            max_retries: 2,
            max_rearrangements: 10,
            max_replans: 2,
            max_parallel: 4,
            max_review_rounds: 3,
            token_budget: None,
            ask_for_tokens: false,
        }
    }
}

/// A volume all jobs of the run mount (Kubernetes only).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SharedVolume {
    pub mount_point: String,
    pub ttl: String,
}

impl Default for SharedVolume {
    fn default() -> Self {
        Self { mount_point: "/shared".into(), ttl: "6h".into() }
    }
}

/// Git conventions handed to coding jobs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RepoConfig {
    pub url: String,
    #[serde(default = "RepoConfig::main")]
    pub base_branch: String,
    /// Commands that must pass on the integrated head.
    #[serde(default)]
    pub verify: Vec<String>,
}

impl RepoConfig {
    fn main() -> String {
        "main".into()
    }
}

/// A text for one job alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobContext {
    /// It is passed over unless this holds for the state, also when that
    /// cannot be told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// A template.
    pub text: String,
}

/// One text, or a list to choose from.
fn contexts<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<JobContext>, D::Error> {
    match Value::deserialize(d)? {
        Value::Null => Ok(Vec::new()),
        Value::String(text) => Ok(vec![JobContext { when: None, text }]),
        list => serde_json::from_value(list).map_err(serde::de::Error::custom),
    }
}

/// One job as planned, by the meta-agent or by the author.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub category: JobCategory,
    pub agent_id: String,
    #[serde(default)]
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// What the job may change: file globs or named parts of an artifact.
    #[serde(default)]
    pub owns: Vec<String>,
    /// Ids from the step's `datasources`.
    #[serde(default)]
    pub datasources: Vec<String>,
    /// The agent of the pool that looks up what this job asks for with
    /// `delegate`, once, without asking the meta-agent. Empty: nobody does,
    /// and the job is told to go on without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<String>,
    /// The step goes on when the job fails for good or needs a person; the jobs
    /// after it are told.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// Of an authored job: it is left out of the plan when this does not hold
    /// for the state. What cannot be told leaves it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Of an authored job: what it gets to read and the other jobs do not. The
    /// first entry that fits counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "contexts")]
    pub context: Vec<JobContext>,
}

impl JobSpec {
    fn is_left_out(&self, state: &Object) -> bool {
        let holds = |when: &String| {
            Condition::parse(when).map_or(true, |when| when.try_eval(state, Missing::Fallback).unwrap_or(true))
        };
        !self.when.as_ref().is_none_or(holds)
    }
}

/// A `dynamic` step's own fields. Unknown ones are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DynamicConfig {
    pub agent_pool: Vec<PoolAgent>,
    /// Dynamic steps whose workers must not work here: nobody checks what they
    /// made themselves.
    pub independent_of: Vec<String>,
    /// Offer carrier's built-in agent for jobs no other agent fits.
    pub default_agent: bool,
    #[serde(rename = "jobs")]
    pub slots: JobSlots,
    /// An authored plan: the meta-agent then only reacts to events.
    pub plan: Option<Vec<JobSpec>>,
    pub datasources: Vec<StepDatasource>,
    pub automation: Automation,
    /// What only a person can settle waits for them as an approval, instead of
    /// ending the step as `needs_human`. A rejection ends it that way.
    pub ask_when_stuck: bool,
    /// Only somebody carrier knows approves what waits for a person; an open
    /// link or a tool does not. Questions can be answered by any of them.
    pub login_required: bool,
    pub limits: Limits,
    /// The meta-agent's LLM; `None` = the deployment's meta-LLM.
    pub dispatcher_provider: Option<String>,
    pub dispatcher_model: Option<String>,
    pub dispatcher_instructions: String,
    pub shared_volume: Option<SharedVolume>,
    pub repo: Option<RepoConfig>,
    /// Repositories (`owner/name`) the jobs' GitHub tokens are limited to. May
    /// be templates, such as `{github_event.repo}`.
    pub github_repositories: Vec<String>,
    /// The jobs can only read on git hosts, also those of a place with
    /// repositories of its own. No repositories alone limits nothing.
    pub github_read_only: bool,
    /// GitHub App that commits the jobs' merges which bring workflow files along.
    pub github_fallback_app: Option<String>,
    /// Narrows the MCP servers of every job; `null` denies a server.
    pub mcp_access: Object,
}

impl Default for DynamicConfig {
    fn default() -> Self {
        Self {
            agent_pool: Vec::new(),
            independent_of: Vec::new(),
            default_agent: true,
            slots: JobSlots::default(),
            plan: None,
            datasources: Vec::new(),
            automation: Automation::default(),
            ask_when_stuck: false,
            login_required: false,
            limits: Limits::default(),
            dispatcher_provider: None,
            dispatcher_model: None,
            dispatcher_instructions: String::new(),
            shared_volume: None,
            repo: None,
            github_repositories: Vec::new(),
            github_read_only: false,
            github_fallback_app: None,
            mcp_access: Object::new(),
        }
    }
}

/// The editor sends numbers as text, too.
fn number<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let value = Value::deserialize(d)?;
    let whole = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()).filter(|n| n.fract() == 0.0);
    let number = whole.filter(|n| (0.0..=f64::from(u32::MAX)).contains(n));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // checked right above
    number.map(|n| n as u32).ok_or_else(|| serde::de::Error::custom(format!("{value} is not a whole number")))
}

/// Only a missing field or `null` means "no limit": a typo must not.
fn budget<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let value = Value::deserialize(d)?;
    if value.is_null() {
        return Ok(None);
    }
    let whole = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()).filter(|n| n.fract() == 0.0);
    // Up to where every whole number is exact.
    let number = whole.filter(|n| (1.0..=9_007_199_254_740_992.0).contains(n));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // checked right above
    number.map(|n| Some(n as u64)).ok_or_else(|| {
        let problem = "is not a whole number of at least 1; leave it out, or set null, for no limit";
        serde::de::Error::custom(format!("{value} {problem}"))
    })
}

fn count<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    number(d).map(Some)
}

/// `name`, which `template` became, if it is `owner/name`.
fn repository(template: &str, name: &str) -> Result<String, String> {
    let name = name.trim();
    let part = |part: &str| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if name.split_once('/').is_some_and(|(owner, repo)| part(owner) && part(repo)) {
        Ok(name.to_owned())
    } else {
        Err(format!("github_repositories: '{template}' names no repository (owner/name)"))
    }
}

/// Read `fields` as `T`; the message starts with the field it is about.
pub(crate) fn read<T: DeserializeOwned>(fields: Object) -> Result<T, String> {
    serde_path_to_error::deserialize(Value::Object(fields)).map_err(|e| match e.path().to_string() {
        path if path == "." => e.inner().to_string(),
        path => format!("{path}: {}", e.inner()),
    })
}

fn repeated<'a>(ids: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut seen = BTreeSet::new();
    let twice: BTreeSet<&str> = ids.filter(|id| !seen.insert(*id)).collect();
    (!twice.is_empty()).then(|| checks::list(twice))
}

impl DynamicConfig {
    /// The step's fields, or everything that is wrong with them. Every message
    /// names the step.
    pub fn parse(step: &Step) -> Result<Self, Vec<String>> {
        let named = |problem: String| format!("step '{}': {problem}", step.id);
        let mut config: Self = read(step.config.clone()).map_err(|problem| vec![named(problem)])?;
        config.name_places();
        let problems = config.problems();
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(problems.into_iter().map(named).collect())
        }
    }

    /// [`Self::parse`] with all problems in one error.
    pub fn of(step: &Step) -> Result<Self> {
        Self::parse(step).map_err(|problems| Error::Invalid(problems.join("; ")))
    }

    fn name_places(&mut self) {
        for entry in self.agent_pool.iter_mut().filter(|entry| !entry.role.is_empty()) {
            if entry.agent_id.trim().is_empty() {
                entry.agent_id.clone_from(&entry.role[0]);
            } else {
                entry.fallback = Some(entry.agent_id.clone());
            }
        }
    }

    fn problems(&self) -> Vec<String> {
        let mut found = self.field_problems();
        if !found.is_empty() {
            return found;
        }
        // The built-in agent joins the pool at run time and fills any category.
        let mut full = self.clone();
        full.offer_default(RuntimeSelection::Default);
        if full.agent_pool.is_empty() {
            found.push(
                "agent_pool is empty — select the agents this workflow may use, or allow the default agent \
                 (default_agent: true)"
                    .into(),
            );
            return found;
        }
        for category in JobCategory::ALL {
            let min = self.slots.of(category).min;
            if min > 0 && !full.agent_pool.iter().any(|a| a.may_fill(category)) {
                found.push(format!("no agent in the pool may fill {category} jobs (jobs.{category}.min is {min})"));
            }
        }
        if let Some(plan) = &self.plan {
            found.extend(checks::jobs(plan, &full, &[]).into_iter().map(|problem| format!("plan: {problem}")));
        }
        found
    }

    fn field_problems(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut bounded = |name: String, value: u32, min: u32, max: u32| {
            if !(min..=max).contains(&value) {
                found.push(format!("{name}: {value} is not between {min} and {max}"));
            }
        };
        let limits = &self.limits;
        bounded("limits.max_total_jobs".into(), limits.max_total_jobs, 1, 500);
        bounded("limits.max_retries".into(), limits.max_retries, 0, 20);
        bounded("limits.max_rearrangements".into(), limits.max_rearrangements, 0, 100);
        bounded("limits.max_replans".into(), limits.max_replans, 0, 10);
        bounded("limits.max_parallel".into(), limits.max_parallel, 1, 32);
        bounded("limits.max_review_rounds".into(), limits.max_review_rounds, 1, 20);
        for (at, agent) in self.agent_pool.iter().enumerate() {
            bounded(format!("agent_pool[{at}].max_instances"), agent.instances(), 1, 32);
        }
        for (at, agent) in self.agent_pool.iter().enumerate() {
            if agent.agent_id.trim().is_empty() {
                found.push(format!("agent_pool[{at}]: agent_id is missing"));
            }
            if agent.optional && (agent.role.is_empty() || agent.fallback.is_some()) {
                found.push(format!("agent_pool[{at}]: optional is for a role without an agent_id"));
            }
            if let Some(when) = &agent.when {
                if !agent.optional {
                    found.push(format!("agent_pool[{at}]: when is for an optional role"));
                }
                if let Err(error) = Condition::parse(when) {
                    found.push(format!("agent_pool[{at}].when: {error}"));
                }
            }
            if let Err(error) = access(&agent.mcp_access) {
                found.push(format!("agent_pool[{at}]: {error}"));
            }
            if agent.github_repositories.as_ref().is_some_and(Vec::is_empty) {
                found.push(format!("agent_pool[{at}]: github_repositories is empty, which would mean all of them"));
            }
        }
        found.extend(access(&self.mcp_access).err().map(|e| e.to_string()));
        let fallback = check_fallback_app(self.github_fallback_app.as_deref(), &self.github_repositories);
        found.extend(fallback.err().map(|e| e.to_string()));
        for category in JobCategory::ALL {
            let JobSlot { min, max } = self.slots.of(category);
            if min > max {
                found.push(format!("jobs.{category}: job slot min ({min}) exceeds max ({max})"));
            }
        }
        let twice = |what: &str, ids: Option<String>| ids.map(|ids| format!("{what} lists {ids} more than once"));
        found.extend(twice("agent_pool", repeated(self.agent_pool.iter().map(|a| a.agent_id.as_str()))));
        found.extend(twice("datasources", repeated(self.datasources.iter().map(|d| d.source_id.as_str()))));
        for job in self.plan.iter().flatten() {
            if job.category == JobCategory::Validation && (job.optional || job.when.is_some()) {
                let why = "a check that did not happen must not look like one that passed";
                found.push(format!("plan: job '{}': a validation job takes no optional or when: {why}", job.id));
            }
            if let Some(Err(error)) = job.when.as_ref().map(|when| Condition::parse(when)) {
                found.push(format!("plan: job '{}': when: {error}", job.id));
            }
            for when in job.context.iter().filter_map(|context| context.when.as_ref()) {
                if let Err(error) = Condition::parse(when) {
                    found.push(format!("plan: job '{}': context: when: {error}", job.id));
                }
            }
        }
        if self.plan.as_ref().is_some_and(Vec::is_empty) {
            found.push("plan is empty: list the jobs, or leave plan out to let the meta-agent plan".into());
        }
        found
    }

    /// Fill in the templates of `github_repositories`, also of the places in
    /// the pool that are open. One that names no repository is an error: an
    /// empty list means all of them.
    pub(crate) fn render_repositories(&mut self, state: &Object) -> Result<(), String> {
        for name in self.github_repositories.iter_mut().filter(|name| name.contains('{')) {
            *name = repository(name, &carrier_expr::render(name, state))?;
        }
        for entry in self.agent_pool.iter_mut().filter(|entry| !entry.is_closed(state)) {
            let Some(listed) = &mut entry.github_repositories else { continue };
            let mut names = Vec::new();
            for template in listed.iter() {
                match carrier_expr::render_value(&json!(template), state) {
                    Value::Array(all) => {
                        for name in &all {
                            names.push(repository(template, name.as_str().unwrap_or_default())?);
                        }
                    }
                    name => names.push(repository(template, name.as_str().unwrap_or_default())?),
                }
            }
            if names.is_empty() {
                return Err(format!("agent_pool: github_repositories of '{}' name no repository", entry.agent_id));
            }
            *listed = names;
        }
        Ok(())
    }

    /// Take the jobs out of the plan whose `when` does not hold. What waited for
    /// one waits for what that one waited for.
    pub(crate) fn leave_out_jobs(&mut self, state: &Object) -> Result<(), String> {
        let Some(plan) = &mut self.plan else { return Ok(()) };
        while let Some(at) = plan.iter().position(|job| job.is_left_out(state)) {
            let gone = plan.remove(at);
            for job in plan.iter_mut().filter(|job| job.depends_on.contains(&gone.id)) {
                job.depends_on.retain(|id| *id != gone.id);
                let inherited: Vec<_> = gone.depends_on.iter().filter(|id| !job.depends_on.contains(id)).collect();
                let inherited: Vec<String> = inherited.into_iter().cloned().collect();
                job.depends_on.extend(inherited);
            }
        }
        if plan.is_empty() {
            return Err("plan: no job is left, `when` holds for none".into());
        }
        Ok(())
    }

    /// Job id → the `context` it gets in this state. Jobs without one are left
    /// out.
    pub fn contexts(&self, state: &Object) -> BTreeMap<String, String> {
        let fits = |context: &&JobContext| context.when.as_ref().is_none_or(|when| surely_holds(when, state));
        let of =
            |job: &JobSpec| Some((job.id.clone(), carrier_expr::render(&job.context.iter().find(fits)?.text, state)));
        self.plan.iter().flatten().filter_map(of).filter(|(_, text)| !text.trim().is_empty()).collect()
    }

    /// Add the built-in agent, unless the author listed it or forbade it;
    /// whether it was added.
    pub fn offer_default(&mut self, runtime: RuntimeSelection) -> bool {
        let wanted = self.wants_default();
        if wanted {
            self.agent_pool.push(PoolAgent::fallback(runtime));
        }
        wanted
    }

    /// Whether the built-in agent is still to be added.
    pub fn wants_default(&self) -> bool {
        self.default_agent && self.agent(DEFAULT_AGENT_ID).is_none()
    }

    pub fn agent(&self, agent_id: &str) -> Option<&PoolAgent> {
        self.agent_pool.iter().find(|a| a.agent_id == agent_id)
    }

    pub fn datasource(&self, source_id: &str) -> Option<&StepDatasource> {
        self.datasources.iter().find(|d| d.source_id == source_id)
    }

    /// Limits of the MCP servers of a job of `agent_id`, outermost first.
    pub fn access_of(&self, agent_id: &str) -> Result<Vec<AccessMap>> {
        let own = self.agent(agent_id).map(|a| &a.mcp_access);
        let layers = std::iter::once(&self.mcp_access).chain(own).filter(|layer| !layer.is_empty());
        layers.map(access).collect()
    }

    /// Operations by data source for a job that was given `sources`. Only
    /// sources enabled for the step count, whatever the job lists.
    pub fn grants(&self, sources: &[String]) -> BTreeMap<String, Vec<String>> {
        let enabled = sources.iter().filter_map(|id| self.datasource(id)).filter(|d| !d.operations.is_empty());
        enabled.map(|d| (d.source_id.clone(), d.operations.clone())).collect()
    }

    pub(crate) fn asks_for_tokens(&self) -> bool {
        self.ask_when_stuck || self.limits.ask_for_tokens
    }

    pub fn bypass(&self) -> bool {
        self.automation == Automation::Bypass
    }
}

fn access(limits: &Object) -> Result<AccessMap> {
    parse_access(&Value::Object(limits.clone()))
}
