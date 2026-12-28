//! How many runs may use an agent runtime at once, across all replicas and
//! everybody's workflows. Runs over the limit queue in order; they do not fail.
//!
//! A runtime is an ACP agent on a machine (`runner:<id>:<agent>`) or any other
//! agent definition (`agent:<id>`). Its limit is the lowest one configured for
//! it; without one nothing is counted.

mod view;

pub use view::Viewer;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{AgentDefinition, RuntimeKind};
use carrier_core::ports::{LeaseStore, Repository};
use carrier_core::{json, Error, Result, Value};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::model::Runner;

const TTL: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(2);
const LONGEST_LOOK: Duration = Duration::from_secs(20);
/// Asking more often than this only loads the database.
const SHORTEST_LOOK: Duration = Duration::from_millis(100);

/// What a limit is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuntimeKey {
    Agent(String),
    Runner { runner_id: String, acp_agent: String },
}

impl fmt::Display for RuntimeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(id) => write!(f, "agent:{id}"),
            Self::Runner { runner_id, acp_agent } => write!(f, "runner:{runner_id}:{acp_agent}"),
        }
    }
}

impl RuntimeKey {
    pub fn parse(key: &str) -> Option<Self> {
        match key.split_once(':')? {
            ("agent", id) => Some(Self::Agent(id.into())),
            ("runner", rest) => {
                let (runner, agent) = rest.split_once(':').unwrap_or((rest, ""));
                Some(Self::Runner { runner_id: runner.into(), acp_agent: agent.into() })
            }
            _ => None,
        }
    }

    /// The runtime of `agent`; `runner` is the machine it runs on, if any.
    pub fn of(agent: &AgentDefinition, runner: Option<&Runner>) -> Self {
        match runner {
            Some(runner) => Self::Runner {
                runner_id: runner.id.clone(),
                acp_agent: acp_agent(agent, Some(runner)).unwrap_or_default(),
            },
            None => Self::Agent(agent.id.clone()),
        }
    }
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
    ttl: Duration,
    poll: Duration,
}

impl Slots {
    pub fn new(
        leases: Arc<dyn LeaseStore>,
        agents: Arc<dyn Repository<AgentDefinition>>,
        runners: Arc<dyn Repository<Runner>>,
    ) -> Self {
        Self { leases, agents, runners, ttl: TTL, poll: POLL }
    }

    /// `ttl`: how long a slot, or a place in the queue, outlives the last sign
    /// of its step (120 s by default). `poll`: how often the next in turn asks
    /// for a slot (2 s), shortened where a place would not survive it. All
    /// replicas must use the same.
    #[must_use]
    pub fn with_timing(mut self, ttl: Duration, poll: Duration) -> Self {
        self.ttl = ttl;
        self.poll = poll.max(SHORTEST_LOOK).min(self.longest_look());
        self
    }

    /// A task that holds a slot or queues for one, and nothing else, must look
    /// at it at least this often, or it loses its place.
    pub(crate) fn longest_look(&self) -> Duration {
        LONGEST_LOOK.min(self.ttl / 3)
    }

    /// When to ask again: the next in turn soon, the others less often.
    pub(crate) fn look_again(&self, place: Queued) -> Duration {
        let position = u32::try_from(place.position).unwrap_or(u32::MAX);
        self.poll.saturating_mul(position).min(self.longest_look())
    }

    /// Every configured limit. Counts private definitions of other people:
    /// they use the same machine.
    pub async fn limits(&self) -> Result<BTreeMap<RuntimeKey, u32>> {
        let runners = self.runners.list().await?;
        let agents = self.agents.list().await?;
        let mut limits = BTreeMap::new();
        for runner in &runners {
            for (acp_agent, limit) in runner_limits(runner, &agents) {
                limits.insert(RuntimeKey::Runner { runner_id: runner.id.clone(), acp_agent }, limit);
            }
        }
        for agent in agents.iter().filter(|a| a.default_runtime != RuntimeKind::Runner) {
            if let Some(limit) = agent.max_concurrency.filter(|limit| *limit > 0) {
                limits.insert(RuntimeKey::Agent(agent.id.clone()), limit);
            }
        }
        Ok(limits)
    }

    /// A claim of `entry` on the runtime of `agent`. The definition's own limit
    /// counts too: it may be one adjusted for the step.
    /// `since`: when the step first waited for this runtime, which orders the queue.
    pub async fn slot(
        &self,
        agent: &AgentDefinition,
        runner: Option<&Runner>,
        entry: Entry,
        since: DateTime<Utc>,
    ) -> Result<Slot> {
        let key = RuntimeKey::of(agent, runner);
        let configured = self.limits().await?.remove(&key);
        let own = agent.max_concurrency.filter(|limit| *limit > 0);
        let limit = configured.into_iter().chain(own).min();
        Ok(Slot { slots: self.clone(), key: key.to_string(), limit, entry, since, heartbeat: None })
    }

    /// Give back the slot, or the place in the queue, of `holder`.
    pub async fn release(&self, key: &str, holder: &str) -> Result<()> {
        self.leases.release(key, holder).await
    }

    async fn keep(&self, key: &str, holder: &str) -> Result<()> {
        if !self.leases.renew(key, holder, self.ttl).await? {
            self.leases.acquire_over(key, holder, self.ttl).await?;
        }
        Ok(())
    }
}

/// One step's claim on a runtime. Dropping it stops the heartbeat, after which
/// the lease expires; [`Self::release`] frees it at once.
pub struct Slot {
    slots: Slots,
    key: String,
    limit: Option<u32>,
    entry: Entry,
    since: DateTime<Utc>,
    heartbeat: Option<JoinHandle<()>>,
}

/// Where a step stands in the queue of a runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Queued {
    pub limit: u32,
    /// From 1.
    pub position: usize,
    pub holders: usize,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(beat) = self.heartbeat.take() {
            beat.abort();
        }
    }
}

impl Slot {
    /// The runtime key, when slots of it are counted.
    pub fn key(&self) -> Option<&str> {
        self.limit.map(|_| self.key.as_str())
    }

    /// Take a slot if it is this step's turn; else its place in the queue. The
    /// place expires: ask again after [`Slots::look_again`].
    pub async fn try_acquire(&mut self) -> Result<Option<Queued>> {
        let Some(limit) = self.limit.filter(|_| self.heartbeat.is_none()) else { return Ok(None) };
        if self.slots.leases.acquire(&self.key, &self.entry.id, limit, self.slots.ttl, self.since).await? {
            self.held().await;
            return Ok(None);
        }
        let (holders, queue) = self.slots.leases.inspect(&self.key).await?;
        let ahead = queue.iter().position(|l| l.holder == self.entry.id).unwrap_or(queue.len());
        Ok(Some(Queued { limit, position: ahead + 1, holders: holders.len() }))
    }

    /// Wait for a turn while something else of the step must be kept open. A
    /// step that holds nothing asks again later instead.
    pub async fn acquire(&mut self) -> Result<()> {
        while self.try_acquire().await?.is_some() {
            tokio::time::sleep(self.slots.poll).await;
        }
        Ok(())
    }

    /// Hold a slot at once, over the limit if need be: the agent of this step
    /// is running already.
    pub async fn retake(&mut self) -> Result<()> {
        if self.limit.is_none() || self.heartbeat.is_some() {
            return Ok(());
        }
        self.slots.leases.acquire_over(&self.key, &self.entry.id, self.slots.ttl).await?;
        self.held().await;
        Ok(())
    }

    /// Name the step in the live view. Only for people: failing changes nothing.
    pub async fn describe(&self) {
        let Value::Object(details) = json!(self.entry) else { return };
        if let Err(error) = self.slots.leases.annotate(&self.key, &self.entry.id, details).await {
            tracing::warn!(key = self.key, holder = self.entry.id, %error, "could not describe a slot");
        }
    }

    async fn held(&mut self) {
        let (slots, key, holder) = (self.slots.clone(), self.key.clone(), self.entry.id.clone());
        self.heartbeat = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(slots.ttl / 4).await;
                // The step runs whether its lease was lost or not.
                if let Err(error) = slots.keep(&key, &holder).await {
                    tracing::warn!(key, holder, %error, "could not renew a concurrency slot");
                }
            }
        }));
        self.describe().await;
    }

    /// Free the slot or leave the queue; it can be acquired again.
    pub async fn release(&mut self) {
        if let Some(beat) = self.heartbeat.take() {
            beat.abort();
        }
        if self.limit.is_some() {
            if let Err(error) = self.slots.release(&self.key, &self.entry.id).await {
                tracing::warn!(key = self.key, holder = self.entry.id, %error, "could not release a concurrency slot");
            }
        }
    }
}

/// The lowest limit configured for each agent on `runner`, by the machine or
/// by one of `agents`.
pub(crate) fn runner_limits(runner: &Runner, agents: &[AgentDefinition]) -> BTreeMap<String, u32> {
    let own = runner.agent_concurrency.iter().map(|(agent, limit)| (agent.clone(), *limit));
    let there = agents.iter().filter(|a| a.default_runtime == RuntimeKind::Runner);
    let there = there.filter(|a| a.runner_id.as_ref() == Some(&runner.id));
    let defined = there.filter_map(|a| Some((acp_agent(a, Some(runner)).unwrap_or_default(), a.max_concurrency?)));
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
        if agent.is_empty() || agent.chars().count() > 128 {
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
