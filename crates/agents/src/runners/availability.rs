//! Whether an agent on a machine can start work now, and if not, why.

use carrier_core::Result;
use chrono::Utc;
use serde::Serialize;

use super::RunnerHub;
use crate::concurrency::RuntimeKey;
use crate::model::{Runner, SignedIn};

/// The first that applies, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Offline,
    SignedOut,
    OutOfQuota,
    /// Every slot under its concurrency limit is taken.
    Busy,
    /// Nothing is known to be in the way, but nobody knows about the login.
    Unchecked,
    Available,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Availability {
    pub state: AgentState,
    /// Its concurrency limit; without one slots are not counted.
    pub slots: Option<u32>,
    pub slots_used: Option<usize>,
    /// Steps queued for a slot.
    pub waiting: Option<usize>,
}

impl RunnerHub {
    /// `online`: whether some replica has the machine. `slots`: the lowest
    /// concurrency limit configured for the agent there.
    pub(crate) async fn availability(
        &self,
        runner: &Runner,
        agent: &str,
        online: bool,
        slots: Option<u32>,
    ) -> Result<Availability> {
        let (mut slots_used, mut waiting) = (None, None);
        if slots.is_some() {
            let key = RuntimeKey::Runner { runner_id: runner.id.clone(), acp_agent: agent.to_owned() };
            let (holders, queue) = self.leases.inspect(&key.to_string()).await?;
            (slots_used, waiting) = (Some(holders.len()), Some(queue.len()));
        }
        let is_full = slots.zip(slots_used).is_some_and(|(slots, used)| used >= slots as usize);
        let signed_in = runner.agent_auth.get(agent).map(|auth| auth.signed_in).unwrap_or_default();
        let state = if !online {
            AgentState::Offline
        } else if signed_in == SignedIn::No {
            AgentState::SignedOut
        } else if Self::limit_of(runner, agent, Utc::now()).is_some() {
            AgentState::OutOfQuota
        } else if is_full {
            AgentState::Busy
        } else if signed_in == SignedIn::Unknown {
            AgentState::Unchecked
        } else {
            AgentState::Available
        };
        Ok(Availability { state, slots, slots_used, waiting })
    }
}
