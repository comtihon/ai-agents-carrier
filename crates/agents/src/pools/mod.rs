//! Runtime pools: which runner agent a pool agent's step runs on.
//!
//! A member is somebody's own runner agent. Only its owner may put it into a
//! pool: that is their consent to run other people's workflows on their
//! machine. They may take it out at any time, and so may whoever edits the
//! pool.
//!
//! All steps of a run share one member, and with it a workspace. The choice is
//! stored, so parallel steps agree on it and it survives a restart.

mod assign;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::{AgentDefinition, AgentProtocol, Caller, Owned, RuntimeKind};
use carrier_core::ports::{Repository, RunStore};
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{TimeDelta, Utc};

pub use assign::{Assignment, Choice, Patience, Waiting};

use crate::concurrency::{acp_agent, runner_limits};
use crate::model::{edit, AgentLimit, PoolAssignment, PoolMember, Runner, RuntimePool};
use crate::ports::Visibility;
use crate::quota::Capacity;
use crate::runners::RunnerHub;

/// Assignments older than this are not shown as runs of a member.
const SHOWN_FOR: TimeDelta = TimeDelta::days(2);
const MAX_SHOWN: usize = 500;

/// A member as a step finds it now.
#[derive(Debug, Clone)]
pub struct Member {
    pub agent: AgentDefinition,
    pub runner: Runner,
    pub acp_agent: Option<String>,
    /// Connected to this process, so that a step can use it.
    pub here: bool,
    pub limit: Option<AgentLimit>,
    /// Known to be signed out on the machine.
    pub signed_out: bool,
}

/// See [`RuntimePools::reach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Some member can take a step now.
    Ready,
    /// Every connected member is signed out.
    SignedOut,
    Nobody,
}

/// See the module documentation.
pub struct RuntimePools {
    pools: Arc<dyn Repository<RuntimePool>>,
    assignments: Arc<dyn Repository<PoolAssignment>>,
    agents: Arc<dyn Repository<AgentDefinition>>,
    runners: Arc<dyn Repository<Runner>>,
    runs: Arc<dyn RunStore>,
    hub: Arc<RunnerHub>,
    visibility: Arc<dyn Visibility>,
}

/// What [`RuntimePools`] is built from.
pub struct PoolStores {
    pub pools: Arc<dyn Repository<RuntimePool>>,
    pub assignments: Arc<dyn Repository<PoolAssignment>>,
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub runners: Arc<dyn Repository<Runner>>,
    pub runs: Arc<dyn RunStore>,
}

impl RuntimePools {
    pub fn new(stores: PoolStores, hub: Arc<RunnerHub>, visibility: Arc<dyn Visibility>) -> Self {
        let PoolStores { pools, assignments, agents, runners, runs } = stores;
        Self { pools, assignments, agents, runners, runs, hub, visibility }
    }

    async fn visible(&self, caller: &Caller, id: &str) -> Result<RuntimePool> {
        let pool = self.pools.get(id).await?.filter(|p| self.visibility.can_see(caller, p.standing()));
        pool.ok_or_else(|| Error::NotFound(format!("Runtime pool '{id}' not found")))
    }

    /// Refuse to change a pool that a definition repository manages.
    pub fn refuse_managed(pool: &RuntimePool) -> Result<()> {
        match &pool.source {
            Some(source) => Err(Error::Forbidden(format!(
                "runtime pool '{}' is managed by repository '{}': change it in git",
                pool.id, source.repo_name
            ))),
            None => Ok(()),
        }
    }

    fn check_member(agent: &AgentDefinition) -> Result<()> {
        if agent.default_runtime != RuntimeKind::Runner || agent.runner_id.as_deref().is_none_or(str::is_empty) {
            return Err(Error::BadRequest(format!(
                "Agent '{}' does not run on a connected machine; only runner agents (default_runtime 'runner') can \
                 join a runtime pool",
                agent.id
            )));
        }
        if agent.protocol != AgentProtocol::Acp {
            return Err(Error::BadRequest(format!("Agent '{}' must speak ACP to join a runtime pool", agent.id)));
        }
        Ok(())
    }

    /// The caller puts their own runner agent into a pool they can see.
    pub async fn join(&self, caller: &Caller, pool_id: &str, agent_id: &str) -> Result<RuntimePool> {
        let pool = self.visible(caller, pool_id).await?;
        Self::refuse_managed(&pool)?;
        let agent = self.agents.get(agent_id).await?.filter(|a| self.visibility.can_see(caller, a.standing()));
        let agent = agent.ok_or_else(|| Error::NotFound(format!("Agent '{agent_id}' not found")))?;
        Self::check_member(&agent)?;
        let subject = caller.subject();
        // Not even a super admin: only the owner may agree to run other
        // people's workflows on the machine.
        let owns = subject.map_or(*caller == Caller::System, |s| agent.ownership.owner_id.as_ref() == Some(&s.id));
        if !owns {
            return Err(Error::Forbidden(format!("Only the owner of agent '{agent_id}' may add it to a runtime pool")));
        }
        let member = PoolMember {
            agent_id: agent.id,
            added_by: subject.map(|s| s.id.clone()),
            added_by_name: subject.and_then(|s| s.name.clone()),
            added_at: Some(Utc::now()),
        };
        self.edit(pool_id, |pool| {
            let new = !pool.has(&member.agent_id);
            if new {
                pool.members.push(member.clone());
            }
            new
        })
        .await
    }

    /// The agent's owner takes it out, or whoever may edit the pool does.
    pub async fn leave(&self, caller: &Caller, pool_id: &str, agent_id: &str) -> Result<RuntimePool> {
        let pool = self.visible(caller, pool_id).await?;
        Self::refuse_managed(&pool)?;
        if !pool.has(agent_id) {
            return Err(Error::NotFound(format!("Agent '{agent_id}' is not a member of runtime pool '{pool_id}'")));
        }
        let agent = self.agents.get(agent_id).await?;
        let owns = caller.subject().zip(agent).is_some_and(|(s, a)| a.ownership.owner_id.as_ref() == Some(&s.id));
        let standing = pool.standing();
        if !(owns
            || self.visibility.can_edit(caller, standing)
            || self.visibility.can_change_visibility(caller, standing))
        {
            return Err(Error::Forbidden(format!(
                "Only the owner of agent '{agent_id}', whoever may edit runtime pool '{pool_id}', or an admin of its \
                 team may remove it"
            )));
        }
        self.edit(pool_id, |pool| remove(pool, agent_id)).await
    }

    async fn edit(&self, id: &str, change: impl FnMut(&mut RuntimePool) -> bool + Send) -> Result<RuntimePool> {
        let pool = edit(&*self.pools, id, change).await?;
        pool.ok_or_else(|| Error::NotFound(format!("Runtime pool '{id}' not found")))
    }

    /// Forget a deleted agent in every pool.
    pub async fn forget_agent(&self, agent_id: &str) -> Result<()> {
        for pool in self.pools.list().await?.into_iter().filter(|p| p.has(agent_id)) {
            edit(&*self.pools, &pool.id, |pool| remove(pool, agent_id)).await?;
        }
        Ok(())
    }

    /// [`Error::Conflict`] while agents use the pool, or
    /// [`Error::Forbidden`] when it is managed in git: call before deleting it.
    pub async fn check_deletable(&self, pool: &RuntimePool) -> Result<()> {
        Self::refuse_managed(pool)?;
        let agents = self.agents.list().await?;
        let uses =
            |a: &&AgentDefinition| a.default_runtime == RuntimeKind::Pool && a.pool_id.as_ref() == Some(&pool.id);
        let users: Vec<&str> = agents.iter().filter(uses).map(|a| a.id.as_str()).collect();
        if users.is_empty() {
            return Ok(());
        }
        Err(Error::Conflict(format!(
            "Runtime pool '{}' is used by agent(s) {}; point them elsewhere first",
            pool.id,
            users.join(", ")
        )))
    }

    /// `None` when the agent or its machine is gone.
    pub(crate) async fn member(&self, agent_id: &str) -> Result<Option<Member>> {
        let agent = self.agents.get(agent_id).await?.filter(|a| a.default_runtime == RuntimeKind::Runner);
        let Some((agent, runner_id)) = agent.and_then(|a| a.runner_id.clone().map(|id| (a, id))) else {
            return Ok(None);
        };
        let Some(runner) = self.runners.get(&runner_id).await? else { return Ok(None) };
        let acp_agent = acp_agent(&agent, Some(&runner));
        let limit = acp_agent.as_deref().and_then(|name| RunnerHub::limit_of(&runner, name, Utc::now())).cloned();
        let signed_out = acp_agent.as_deref().is_some_and(|name| runner.is_signed_out(name));
        Ok(Some(Member { here: self.hub.is_here(&runner.id), agent, runner, acp_agent, limit, signed_out }))
    }

    /// A member outside `exclude` that is connected, has quota and is not
    /// signed out.
    pub(crate) async fn available(&self, pool: &RuntimePool, exclude: &[String]) -> Result<Option<Member>> {
        for candidate in pool.members.iter().filter(|m| !exclude.contains(&m.agent_id)) {
            let member = self.member(&candidate.agent_id).await?;
            if let Some(member) = member.filter(|m| m.here && m.limit.is_none() && !m.signed_out) {
                return Ok(Some(member));
            }
        }
        Ok(None)
    }

    /// Whether a step can use some member now.
    pub(crate) async fn reach(&self, pool: &RuntimePool) -> Result<Reach> {
        let mut reach = Reach::Nobody;
        for candidate in &pool.members {
            match self.member(&candidate.agent_id).await?.filter(|m| m.here) {
                Some(member) if !member.signed_out => return Ok(Reach::Ready),
                Some(_) => reach = Reach::SignedOut,
                None => {}
            }
        }
        Ok(reach)
    }

    pub(crate) async fn owned_by(&self, owner_id: &str) -> Result<Vec<RuntimePool>> {
        let mut pools = self.pools.list().await?;
        pools.retain(|p| p.ownership.owner_id.as_deref() == Some(owner_id));
        pools.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(pools)
    }

    /// Unfinished runs by the member they use.
    async fn runs_by_member(&self, pool_id: &str) -> Result<BTreeMap<String, Vec<Value>>> {
        let filter = Object::from_iter([("pool_id".to_owned(), json!(pool_id))]);
        let since = Utc::now() - SHOWN_FOR;
        let mut assignments = self.assignments.find(filter).await?;
        assignments.retain(|a| a.assigned_at >= since);
        assignments.sort_by_key(|a| std::cmp::Reverse(a.assigned_at));
        assignments.truncate(MAX_SHOWN);
        let mut runs: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for assignment in assignments {
            let status = self.runs.get(&assignment.run_id).await?.map(|run| run.status);
            if !status.is_some_and(|s| s.is_terminal()) {
                runs.entry(assignment.agent_id).or_default().push(json!({
                    "run_id": assignment.run_id, "assigned_at": assignment.assigned_at, "run_status": status,
                }));
            }
        }
        Ok(runs)
    }

    /// A pool as the API shows it: its members, who is online and which runs
    /// use them. Of a member's agent only the name and owner: the definition
    /// may be private. Fields that depend on the caller's rights are added by
    /// the server.
    pub async fn present(&self, pool: &RuntimePool) -> Result<Value> {
        let mut data = json!(pool);
        if let Some(fields) = data.as_object_mut() {
            fields.remove("cursor");
        }
        let mut runs = self.runs_by_member(&pool.id).await?;
        let (mut platforms, mut agents, mut agents_online) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
        let (mut online_count, mut available_count) = (0, 0);
        let mut members = Vec::new();
        let definitions = self.agents.list().await?;
        for entry in &pool.members {
            let member = self.member(&entry.agent_id).await?;
            let online = match &member {
                Some(member) => self.hub.is_online(&member.runner.id).await?,
                None => false,
            };
            let limit = member.as_ref().and_then(|m| m.limit.as_ref()).filter(|_| online);
            if let Some(member) = &member {
                let platform = if member.runner.os.is_empty() { "unknown" } else { &member.runner.os };
                *platforms.entry(platform.to_owned()).or_insert(0) += 1;
                let name = member.acp_agent.clone().unwrap_or_else(|| "default".into());
                if online {
                    *agents_online.entry(name.clone()).or_insert(0) += 1;
                    online_count += 1;
                    available_count += u32::from(limit.is_none() && !member.signed_out);
                }
                *agents.entry(name).or_insert(0) += 1;
            }
            let auth = member.as_ref().and_then(|m| m.runner.agent_auth.get(m.acp_agent.as_ref()?)).cloned();
            let auth = auth.unwrap_or_default();
            let (mut availability, mut quota) = (None, Vec::new());
            if let Some((member, name)) = member.as_ref().and_then(|m| Some((m, m.acp_agent.as_deref()?))) {
                let slots = runner_limits(&member.runner, &definitions).remove(name);
                availability = Some(self.hub.availability(&member.runner, name, online, slots).await?);
                quota = member.runner.current_quota(name, Utc::now());
            }
            let (agent, runner) = (member.as_ref().map(|m| &m.agent), member.as_ref().map(|m| &m.runner));
            members.push(json!({
                "agent_id": entry.agent_id,
                "name": agent.map(|a| &a.name),
                "owner_name": agent.map(|a| &a.ownership.owner_name),
                "visibility": agent.map(|a| a.ownership.visibility),
                "runner_name": runner.map(|r| &r.name),
                "platform": runner.map(|r| &r.os),
                "acp_agent": member.as_ref().and_then(|m| m.acp_agent.as_ref()),
                "online": online,
                "usable": member.is_some(),
                "signed_in": auth.signed_in,
                "auth_checked_at": auth.checked_at,
                "availability": availability,
                "quota": quota,
                "last_seen": runner.and_then(|r| r.last_seen),
                "limited_until": limit.map(|l| l.until.map_or(json!("unknown"), |until| json!(until))),
                "added_by_name": entry.added_by_name,
                "added_at": entry.added_at,
                "runs": runs.remove(&entry.agent_id).unwrap_or_default(),
            }));
        }
        data["member_count"] = json!(members.len());
        data["members"] = json!(members);
        data["platforms"] = json!(platforms);
        data["agents"] = json!(agents);
        data["agents_online"] = json!(agents_online);
        data["online_count"] = json!(online_count);
        data["available_count"] = json!(available_count);
        Ok(data)
    }
}

fn remove(pool: &mut RuntimePool, agent_id: &str) -> bool {
    let before = pool.members.len();
    pool.members.retain(|m| m.agent_id != agent_id);
    pool.members.len() < before
}

#[async_trait]
impl Capacity for RuntimePools {
    async fn has_capacity(&self, key: &str) -> Result<bool> {
        let Some(id) = key.strip_prefix("pool:") else { return Ok(false) };
        match self.pools.get(id).await? {
            Some(pool) => Ok(self.available(&pool, &[]).await?.is_some()),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests;
