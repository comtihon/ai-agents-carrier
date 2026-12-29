//! How many steps may use an agent at once, across all replicas and
//! everybody's workflows. Steps over a limit queue in order; they do not fail.
//!
//! There are two stages, each with its own limit and queue: the agent
//! definition (`agent:<id>`), then, for an agent on a machine, that machine's
//! ACP agent (`runner:<id>:<agent>`). In this order, so that a machine is never
//! held for a step that waits for its agent. The stage before both, the
//! workflow, belongs to the run service. Without a limit nothing is counted.

mod overview;
mod upgrade;
mod view;

pub use overview::Overview;
pub use upgrade::{CopiedLimits, SeparateLimits};
pub use view::Viewer;

use std::collections::BTreeMap;
use std::sync::Arc;

pub use carrier_core::concurrency::LimitKey;
use carrier_core::concurrency::SlotTiming;
use carrier_core::model::{AgentDefinition, RuntimeKind};
use carrier_core::ports::{LeaseStore, Repository};
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::model::Runner;

/// The key of the agent that does the steps of `agent` on `runner`.
fn runtime_key(agent: &AgentDefinition, runner: &Runner) -> LimitKey {
    let acp_agent = acp_agent(agent, Some(runner)).unwrap_or_default();
    LimitKey::Runner { runner_id: runner.id.clone(), acp_agent }
}

/// The ACP agent a definition uses: its own, else the machine's default.
pub fn acp_agent(agent: &AgentDefinition, runner: Option<&Runner>) -> Option<String> {
    let named = agent.acp_agent.clone().filter(|a| !a.is_empty());
    named.or_else(|| runner?.default_agent.clone().filter(|a| !a.is_empty()))
}

/// The step that wants a slot; stored with its lease for the live view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The agent task: the same step finds its place again after a restart.
    /// It is the holder of the lease, so not one of the lease's details.
    #[serde(skip)]
    pub id: String,
    pub run_id: String,
    pub step_id: String,
    pub agent_id: String,
    pub workflow_id: String,
}

/// Hands out the slots.
#[derive(Clone)]
pub struct Slots {
    leases: Arc<dyn LeaseStore>,
    agents: Arc<dyn Repository<AgentDefinition>>,
    runners: Arc<dyn Repository<Runner>>,
    timing: SlotTiming,
}

impl Slots {
    pub fn new(
        leases: Arc<dyn LeaseStore>,
        agents: Arc<dyn Repository<AgentDefinition>>,
        runners: Arc<dyn Repository<Runner>>,
    ) -> Self {
        Self { leases, agents, runners, timing: SlotTiming::default() }
    }

    #[must_use]
    pub fn with_timing(self, timing: SlotTiming) -> Self {
        Self { timing, ..self }
    }

    pub(crate) fn timing(&self) -> SlotTiming {
        self.timing
    }

    /// Every configured limit. Counts private definitions of other people:
    /// they use the same machine.
    pub async fn limits(&self) -> Result<BTreeMap<LimitKey, u32>> {
        let runners = self.runners.list().await?;
        let agents = self.agents.list().await?;
        let mut limits = BTreeMap::new();
        for runner in &runners {
            for (acp_agent, limit) in runner_limits(runner, &agents) {
                limits.insert(LimitKey::Runner { runner_id: runner.id.clone(), acp_agent }, limit);
            }
        }
        for agent in &agents {
            if let Some(limit) = limit_of(agent) {
                limits.insert(LimitKey::Agent(agent.id.clone()), limit);
            }
        }
        Ok(limits)
    }

    /// A claim of `entry` on `agent` and, for an agent on a machine, on
    /// `runner`. The limit is the one of the definition given: it may be one
    /// adjusted for the step.
    /// `since`: when the step first waited, which orders the queues.
    pub async fn slot(
        &self,
        agent: &AgentDefinition,
        runner: Option<&Runner>,
        entry: Entry,
        since: DateTime<Utc>,
    ) -> Result<Slot> {
        let mut stages = Vec::new();
        if let Some(limit) = limit_of(agent) {
            stages.push(Stage::new(&LimitKey::Agent(agent.id.clone()), limit));
        }
        if let Some(runner) = runner {
            let key = runtime_key(agent, runner);
            let agents = if is_bounded_by_agents(runner) { self.agents.list().await? } else { Vec::new() };
            let limit = match &key {
                LimitKey::Runner { acp_agent, .. } => runner_limits(runner, &agents).remove(acp_agent),
                _ => None,
            };
            stages.extend(limit.map(|limit| Stage::new(&key, limit)));
        }
        Ok(Slot { slots: self.clone(), stages, entry, since })
    }

    /// Give back the slot, or the place in the queue, of `holder`.
    pub async fn release(&self, key: &str, holder: &str) -> Result<()> {
        self.leases.release(key, holder).await
    }

    async fn keep(&self, key: &str, holder: &str) -> Result<()> {
        if !self.leases.renew(key, holder, self.timing.ttl).await? {
            self.leases.acquire_over(key, holder, self.timing.ttl).await?;
        }
        Ok(())
    }
}

/// One limit a step has to pass.
struct Stage {
    name: &'static str,
    key: String,
    limit: u32,
    /// Runs while the slot is held.
    heartbeat: Option<JoinHandle<()>>,
}

impl Stage {
    fn new(key: &LimitKey, limit: u32) -> Self {
        Self { name: key.stage(), key: key.to_string(), limit, heartbeat: None }
    }

    fn stop(&mut self) {
        if let Some(beat) = self.heartbeat.take() {
            beat.abort();
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One step's claim on its agent and its runtime. Dropping it stops the
/// heartbeats, after which the leases expire; [`Self::release`] frees them at
/// once.
pub struct Slot {
    slots: Slots,
    /// In the order they are taken.
    stages: Vec<Stage>,
    entry: Entry,
    since: DateTime<Utc>,
}

/// Where a step stands in the queue of a stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    /// `agent` or `runtime`.
    pub stage: &'static str,
    pub key: String,
    pub limit: u32,
    /// From 1.
    pub position: usize,
    pub holders: usize,
}

impl Slot {
    /// The keys whose slots are counted, in the order they are taken.
    pub fn keys(&self) -> Vec<String> {
        self.stages.iter().map(|stage| stage.key.clone()).collect()
    }

    /// Take the slots whose turn it is; else the place in the first queue where
    /// it is not. Slots of the stages before are kept meanwhile. All of it
    /// expires: ask again after [`SlotTiming::look_again`].
    pub async fn try_acquire(&mut self) -> Result<Option<Queued>> {
        let Self { slots, stages, entry, since } = self;
        for stage in stages.iter_mut().filter(|stage| stage.heartbeat.is_none()) {
            let Stage { name, key, limit, .. } = stage;
            if slots.leases.acquire(key, &entry.id, *limit, slots.timing.ttl, *since).await? {
                slots.held(stage, entry).await;
                continue;
            }
            let (holders, queue) = slots.leases.inspect(key).await?;
            let ahead = queue.iter().position(|l| l.holder == entry.id).unwrap_or(queue.len());
            let (key, position) = (key.clone(), ahead + 1);
            return Ok(Some(Queued { stage: name, key, limit: *limit, position, holders: holders.len() }));
        }
        Ok(None)
    }

    /// Wait for a turn while something else of the step must be kept open. A
    /// step that holds nothing asks again later instead.
    pub async fn acquire(&mut self) -> Result<()> {
        while self.try_acquire().await?.is_some() {
            tokio::time::sleep(self.slots.timing.poll).await;
        }
        Ok(())
    }

    /// Hold the slots at once, over the limits if need be: the agent of this
    /// step is running already.
    pub async fn retake(&mut self) -> Result<()> {
        let Self { slots, stages, entry, .. } = self;
        for stage in stages.iter_mut().filter(|stage| stage.heartbeat.is_none()) {
            slots.leases.acquire_over(&stage.key, &entry.id, slots.timing.ttl).await?;
            slots.held(stage, entry).await;
        }
        Ok(())
    }

    /// Name the step in the live view of `key`.
    pub async fn describe(&self, key: &str) {
        self.slots.describe(key, &self.entry).await;
    }

    /// Free the slots and leave the queues; they can be acquired again.
    pub async fn release(&mut self) {
        // The scarcer one first.
        for stage in self.stages.iter_mut().rev() {
            stage.stop();
            if let Err(error) = self.slots.release(&stage.key, &self.entry.id).await {
                let (key, holder) = (&stage.key, &self.entry.id);
                tracing::warn!(key, holder, %error, "could not release a concurrency slot");
            }
        }
    }
}

impl Slots {
    /// Only for people: failing changes nothing.
    async fn describe(&self, key: &str, entry: &Entry) {
        let Value::Object(details) = json!(entry) else { return };
        if let Err(error) = self.leases.annotate(key, &entry.id, details).await {
            tracing::warn!(key, holder = entry.id, %error, "could not describe a slot");
        }
    }

    async fn held(&self, stage: &mut Stage, entry: &Entry) {
        let (slots, key, holder) = (self.clone(), stage.key.clone(), entry.id.clone());
        stage.heartbeat = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(slots.timing.ttl / 4).await;
                // The step runs whether its lease was lost or not.
                if let Err(error) = slots.keep(&key, &holder).await {
                    tracing::warn!(key, holder, %error, "could not renew a concurrency slot");
                }
            }
        }));
        self.describe(&stage.key, entry).await;
    }
}

/// The limit of a definition. 0 is none.
fn limit_of(agent: &AgentDefinition) -> Option<u32> {
    agent.max_concurrency.filter(|limit| *limit > 0)
}

/// Whether the limits of agent definitions hold for the whole of the machine's
/// agent they use, as they did for every machine once. For the others they were
/// copied to the machine ([`SeparateLimits`]); the limits of one from a
/// repository are not carrier's to write.
fn is_bounded_by_agents(runner: &Runner) -> bool {
    runner.source.is_some()
}

/// The limit of each agent on `runner`. `agents`: all definitions.
pub(crate) fn runner_limits(runner: &Runner, agents: &[AgentDefinition]) -> BTreeMap<String, u32> {
    if is_bounded_by_agents(runner) {
        return lowest_limits(runner, agents);
    }
    runner.agent_concurrency.iter().filter(|(_, limit)| **limit > 0).map(|(a, l)| (a.clone(), *l)).collect()
}

/// The definitions that run on an agent of `runner`, with that agent's name.
fn users_of<'a>(
    runner: &'a Runner,
    agents: &'a [AgentDefinition],
) -> impl Iterator<Item = (String, &'a AgentDefinition)> {
    let there = agents.iter().filter(|a| a.default_runtime == RuntimeKind::Runner);
    let there = there.filter(|a| a.runner_id.as_ref() == Some(&runner.id));
    there.map(|a| (acp_agent(a, Some(runner)).unwrap_or_default(), a))
}

/// The lowest limit configured for each agent on `runner`, by the machine or
/// by one of `agents`.
fn lowest_limits(runner: &Runner, agents: &[AgentDefinition]) -> BTreeMap<String, u32> {
    let own = runner.agent_concurrency.iter().map(|(agent, limit)| (agent.clone(), *limit));
    let defined = users_of(runner, agents).filter_map(|(name, agent)| Some((name, limit_of(agent)?)));
    let mut limits = BTreeMap::new();
    for (agent, limit) in own.chain(defined).filter(|(_, limit)| *limit > 0) {
        limits.entry(agent).and_modify(|l: &mut u32| *l = limit.min(*l)).or_insert(limit);
    }
    limits
}

/// `current` with `changes` applied; 0 or `None` removes a limit.
pub fn merge_limits(
    current: &BTreeMap<String, u32>,
    changes: &BTreeMap<String, Option<u32>>,
) -> Result<BTreeMap<String, u32>> {
    let mut merged = current.clone();
    for (agent, limit) in changes {
        let agent = agent.trim();
        // An upgrade may have given the machine's unnamed agent a limit.
        let named = !agent.is_empty() || current.contains_key(agent);
        if !named || agent.chars().count() > 128 {
            return Err(Error::BadRequest("agent_concurrency needs agent names (1-128 characters)".into()));
        }
        match limit.filter(|l| *l > 0) {
            Some(limit) => merged.insert(agent.to_owned(), limit),
            None => merged.remove(agent),
        };
    }
    Ok(merged)
}

#[cfg(test)]
mod tests;
