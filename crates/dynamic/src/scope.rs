//! What one execution of a dynamic step works with: who works in it, where they
//! run and what they are asked.

use std::collections::{BTreeMap, BTreeSet};

use carrier_agents::concurrency::acp_agent;
use carrier_agents::default_agent::DEFAULT_AGENT_ID;
use carrier_agents::limits::quota_key;
use carrier_agents::usage::RuntimeSelection;
use carrier_core::model::{AgentDefinition, Run, RuntimeKind};
use carrier_core::selection::may_fill;
use carrier_core::{Error, Result};
use carrier_expr::{python_str, render};
use carrier_graph::NodeContext;
use serde::Deserialize;

use crate::casting::Cast;
use crate::config::JobCategory;
use crate::dag::Scope;
use crate::ledger::Account;
use crate::meta::roster;
use crate::node::DynamicNode;
use crate::record::DynamicRecord;

impl DynamicNode {
    /// What this execution works with; the inner error fails the step. `cast`
    /// is who works in this plan; it is filled when the plan is new.
    pub(crate) async fn scope(&self, ctx: &NodeContext, run: &Run, cast: &mut Cast) -> Result<Result<Scope, String>> {
        let failed = |problem: String| Ok(Err(format!("dynamic step '{}': {problem}", self.step_id)));
        let mut config = self.config.clone();
        if let Err(problem) = config.render_repositories(&ctx.state) {
            return failed(problem);
        }
        if let Err(problem) = config.leave_out_jobs(&ctx.state) {
            return failed(problem);
        }
        let excluded = self.workers_of(run, &config.independent_of)?;
        let mut vacancy = None;
        if config.asks_for_roles() && (cast.is_empty() || !config.is_complete(cast)) {
            let agents = self.deps.agents.list().await?;
            let (found, problem) = config.cast(&agents, self.owner_id.as_deref(), &excluded, &ctx.state);
            *cast = found;
            match problem {
                Some(problem) if excluded.is_empty() => return failed(problem),
                Some(problem) => {
                    let steps = config.independent_of.join(", ");
                    vacancy =
                        Some(format!("Nobody who did not work in {steps} can do this ({problem}). Please check it."));
                }
                None => {}
            }
        }
        if let Some(named) = config.agent_pool.iter().find(|e| e.role.is_empty() && excluded.contains(&e.agent_id)) {
            vacancy = Some(format!("Agent '{}' must not check its own work. Please check it.", named.agent_id));
        }
        let chosen: BTreeSet<String> = cast.values().cloned().collect();
        config.assign(cast);
        if config.wants_default()
            && !excluded.contains(DEFAULT_AGENT_ID)
            && self.deps.agents.get(DEFAULT_AGENT_ID).await?.is_some()
        {
            config.offer_default(self.owners_runtime().await?);
        }
        let (mut agents, mut keys) = (Vec::new(), BTreeMap::new());
        for entry in &mut config.agent_pool {
            let id = &entry.agent_id;
            let Some(agent) = self.deps.agents.get(id).await? else {
                return failed(format!("agent '{id}' in the pool does not exist"));
            };
            if chosen.contains(id) && !may_fill(&agent, self.owner_id.as_deref()) {
                return failed(format!("others than the workflow's owner may change agent '{id}' now"));
            }
            let unplaced = agent.default_runtime == RuntimeKind::Local && entry.runtime == RuntimeSelection::Default;
            if agent.managed_by.is_some() && unplaced {
                // Nobody has said yet where the shipped agent runs.
                entry.runtime = self.owners_runtime().await?;
            }
            let agent = entry.usage().apply(agent)?;
            keys.insert(id.clone(), self.account(agent.clone()).await?);
            agents.push(agent);
        }
        let request = match &self.request_template {
            Some(template) => render(template, &ctx.state),
            None => ctx.state.get("request").filter(|r| !r.is_null()).map(python_str).unwrap_or_default(),
        };
        Ok(Ok(Scope {
            vacancy,
            run_id: ctx.run_id.clone(),
            account: Account::of(run, &self.step_id),
            roster: roster(&config, &agents),
            contexts: config.contexts(&ctx.state),
            config,
            wants_solution: self.wants_solution,
            request,
            keys,
            fail_on_quota: self.workflow.fail_on_quota,
        }))
    }

    /// Everybody who did more than check in `steps`.
    fn workers_of(&self, run: &Run, steps: &[String]) -> Result<BTreeSet<String>> {
        let mut workers = BTreeSet::new();
        for step in steps {
            let Some(stored) = run.dynamic.get(step).filter(|record| !record.is_null()) else { continue };
            let record = DynamicRecord::deserialize(stored)
                .map_err(|e| Error::Internal(format!("step '{step}': its stored plan cannot be read: {e}")))?;
            let made = record.jobs.into_iter().filter(|job| job.category != JobCategory::Validation);
            workers.extend(made.map(|job| job.agent_id.clone()));
        }
        Ok(workers)
    }

    /// Where an agent without a runtime of its own runs.
    async fn owners_runtime(&self) -> Result<RuntimeSelection> {
        match &self.deps.owners {
            Some(owners) => owners.of(self.owner_id.as_deref()).await,
            None => Ok(RuntimeSelection::Default),
        }
    }

    /// Whose quota the agent spends.
    async fn account(&self, mut agent: AgentDefinition) -> Result<String> {
        if let (RuntimeKind::Runner, Some(id)) = (agent.default_runtime, &agent.runner_id) {
            let runner = self.deps.runners.get(id).await?;
            agent.acp_agent = acp_agent(&agent, runner.as_ref());
        }
        Ok(quota_key(&agent))
    }
}
