//! Where an ACP agent runs. The session driver knows nothing else about it.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::Result;

use super::transport::Dial;
use crate::model::Runner;
use crate::ports::Binding;
use crate::runtimes::Assignment;

/// How to reach a started agent. Empty for a connected machine: it dials
/// carrier.
#[derive(Clone, Default)]
pub(crate) struct Address {
    pub agent_url: Option<String>,
    pub token: Option<String>,
}

/// Why a machine cannot be used now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Absence {
    /// Nobody has it: wait this long.
    Offline(Duration),
    /// Another replica has it. It may come here, so it is waited for as long
    /// as it takes.
    Elsewhere,
    /// This process is about to exit, and gave its machines away: nothing said
    /// about them here means anything.
    HandedOver,
}

#[async_trait]
pub(crate) trait Site: Send + Sync {
    /// The machine as it describes itself now; `None` for an agent carrier
    /// started.
    async fn machine(&self) -> Result<Option<Runner>> {
        Ok(None)
    }
    /// The agent the machine is asked for; `None` = its only one.
    fn acp_agent(&self) -> Option<&str> {
        None
    }
    /// Whether [`Self::dial`] connects at once.
    fn is_ready(&self) -> bool {
        true
    }
    /// What to do about a machine that is not ready.
    async fn absence(&self) -> Result<Absence> {
        Ok(Absence::HandedOver)
    }
    /// Start whatever the agent runs in.
    async fn start(&self, job: &Assignment) -> Result<Address>;
    /// How to reach what [`Self::start`] started for this task earlier, at
    /// `agent_url`; `None` when it is gone.
    async fn find(&self, job: &Assignment, agent_url: Option<String>) -> Option<Address> {
        let _ = job;
        Some(Address { agent_url, token: None })
    }
    fn dial(&self, address: &Address) -> Result<Arc<dyn Dial>>;
    /// Who presents the grants, and where they reach carrier.
    fn audience(&self, job: &Assignment) -> (Binding, String);
    /// The provider account behind the agent is out of quota, or not any more.
    async fn set_limit(&self, limit: Option<crate::model::AgentLimit>) {
        let _ = limit;
    }
    /// What the agent said about the quota of that account.
    async fn set_quota(&self, meters: Vec<crate::limits::meters::QuotaMeter>) {
        let _ = meters;
    }
    /// The machine restarted while the agent worked on a turn.
    async fn restarted(&self) {}
    /// Remove what [`Self::start`] started.
    async fn stop(&self, job: &Assignment) {
        let _ = job;
    }
}
