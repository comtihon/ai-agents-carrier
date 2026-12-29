//! Every concurrency limit with where it is set and what it does now, behind
//! `GET /concurrency/limits`.

use std::collections::HashMap;

use carrier_core::model::{AgentDefinition, ItemSource, Owned, Permission};
use carrier_core::{json, Result, Value};
use serde::Serialize;

use super::upgrade::Copied;
use super::view::{title, Names, Occupancy, Viewer};
use super::{is_bounded_by_agents, limit_of, runner_limits, users_of, CopiedLimits, LimitKey, Slots};
use crate::model::Runner;

/// The limits of the items a viewer can see, by stage.
#[derive(Debug, Default, Serialize)]
pub struct Overview {
    pub workflows: Vec<Value>,
    pub agents: Vec<Value>,
    pub runtimes: Vec<Value>,
}

/// One limit, before anybody asked who uses it.
struct Found {
    key: LimitKey,
    name: String,
    limit: u32,
    source: Value,
    can_edit: bool,
    runner_name: Option<String>,
}

fn source(kind: &str, id: &str, name: &str, field: &str, repo: Option<&ItemSource>) -> Value {
    json!({
        "type": kind, "id": id, "name": name, "field": field,
        "repo": repo.map(|repo| &repo.repo_name), "copied_from": null,
    })
}

fn agent_title(agent: &AgentDefinition) -> &str {
    if agent.name.is_empty() {
        &agent.id
    } else {
        &agent.name
    }
}

impl Slots {
    /// Limits of items the viewer cannot see are left out; runs they cannot
    /// see are counted but not named. `only`: just this one.
    pub async fn overview(
        &self,
        only: Option<&LimitKey>,
        viewer: &Viewer<'_>,
        copied: &CopiedLimits,
    ) -> Result<Overview> {
        let wanted = |found: &Found| only.is_none_or(|only| *only == found.key);
        let mut names = Names::new();
        let mut overview = Overview::default();
        let agents = self.agents.list().await?;
        let mut found = Self::workflow_limits(viewer).await?;
        found.extend(Self::agent_limits(viewer, &agents));
        for runner in self.runners.list().await? {
            if viewer.visibility.can_see(viewer.caller, runner.standing()) {
                found.extend(Self::machine_limits(viewer, &runner, &agents, copied).await?);
            }
        }
        found.retain(wanted);
        found.sort_by_cached_key(|limit| (limit.name.to_lowercase(), limit.key.clone()));
        for limit in found {
            let key = limit.key.to_string();
            let Occupancy { holders, queue } = self.occupancy(&key, viewer, &mut names).await?;
            let (workflow_id, agent_id, runner) = match &limit.key {
                LimitKey::Workflow(id) => (Some(id), None, None),
                LimitKey::Agent(id) => (None, Some(id), None),
                LimitKey::Runner { runner_id, acp_agent } => (None, None, Some((runner_id, acp_agent))),
            };
            let row = json!({
                "key": key,
                "kind": limit.key.stage(),
                "name": limit.name,
                "workflow_id": workflow_id,
                "agent_id": agent_id,
                "runner_id": runner.map(|(id, _)| id),
                "runner_name": limit.runner_name,
                "acp_agent": runner.map(|(_, agent)| agent).filter(|agent| !agent.is_empty()),
                "limit": limit.limit,
                "used": holders.len(),
                "holders": holders,
                "queue": queue,
                "source": limit.source,
                "can_edit": limit.can_edit,
            });
            match limit.key {
                LimitKey::Workflow(_) => overview.workflows.push(row),
                LimitKey::Agent(_) => overview.agents.push(row),
                LimitKey::Runner { .. } => overview.runtimes.push(row),
            }
        }
        Ok(overview)
    }

    async fn workflow_limits(viewer: &Viewer<'_>) -> Result<Vec<Found>> {
        let mut found = Vec::new();
        for workflow in viewer.workflows.list().await? {
            let Some(limit) = workflow.max_concurrency.filter(|limit| *limit > 0) else { continue };
            if !viewer.policy.can_see(viewer.caller, &workflow) {
                continue;
            }
            let name = title(&workflow);
            found.push(Found {
                source: source("workflow", &workflow.id, &name, "max_concurrency", workflow.source.as_ref()),
                can_edit: !workflow.readonly && viewer.may_edit(&workflow),
                key: LimitKey::Workflow(workflow.id),
                name,
                limit,
                runner_name: None,
            });
        }
        Ok(found)
    }

    fn agent_limits(viewer: &Viewer<'_>, agents: &[AgentDefinition]) -> Vec<Found> {
        let limited = agents.iter().filter_map(|agent| Some((agent, limit_of(agent)?)));
        let seen = limited.filter(|(agent, _)| viewer.visibility.can_see(viewer.caller, agent.standing()));
        let found = seen.map(|(agent, limit)| Found {
            key: LimitKey::Agent(agent.id.clone()),
            name: agent_title(agent).to_owned(),
            limit,
            source: source("agent", &agent.id, agent_title(agent), "max_concurrency", agent.source.as_ref()),
            can_edit: viewer.may_edit(agent),
            runner_name: None,
        });
        found.collect()
    }

    async fn machine_limits(
        viewer: &Viewer<'_>,
        runner: &Runner,
        agents: &[AgentDefinition],
        copied: &CopiedLimits,
    ) -> Result<Vec<Found>> {
        let sees = |agent: &AgentDefinition| viewer.visibility.can_see(viewer.caller, agent.standing());
        let by_id: HashMap<&str, &AgentDefinition> = agents.iter().map(|a| (a.id.as_str(), a)).collect();
        let mut found = Vec::new();
        for (acp_agent, limit) in runner_limits(runner, agents) {
            let key = LimitKey::Runner { runner_id: runner.id.clone(), acp_agent: acp_agent.clone() };
            let field = format!("agent_concurrency.{acp_agent}");
            let mut origin = source("runner", &runner.id, runner.title(), &field, runner.source.as_ref());
            if runner.agent_concurrency.get(&acp_agent) != Some(&limit) {
                // Only for a machine that agents still have a say on.
                let mut users = users_of(runner, agents).filter(|(name, _)| *name == acp_agent);
                if let Some((_, agent)) = users.find(|(_, agent)| limit_of(agent) == Some(limit)) {
                    let shown = Some(agent).filter(|agent| sees(agent));
                    origin = json!({
                        "type": "agent", "id": shown.map(|a| &a.id), "name": shown.map(agent_title),
                        "field": "max_concurrency", "repo": runner.source.as_ref().map(|repo| &repo.repo_name),
                        "copied_from": null,
                    });
                }
            } else if let Some(Copied { agent_ids, at, .. }) = copied.of(&key, limit).await? {
                let shown = agent_ids.iter().filter_map(|id| by_id.get(id.as_str())).filter(|agent| sees(agent));
                let shown: Vec<_> = shown.map(|a| json!({ "id": a.id, "name": agent_title(a) })).collect();
                let hidden = agent_ids.len() - shown.len();
                origin["copied_from"] = json!({ "agents": shown, "hidden": hidden, "at": at });
            }
            found.push(Found {
                key,
                name: runner.title().to_owned(),
                limit,
                source: origin,
                can_edit: !is_bounded_by_agents(runner) && viewer.may_edit(runner),
                runner_name: Some(runner.title().to_owned()),
            });
        }
        Ok(found)
    }
}

impl Viewer<'_> {
    fn may_edit(&self, item: &impl Owned) -> bool {
        self.caller.has(Permission::Write) && self.visibility.can_edit(self.caller, item.standing())
    }
}
