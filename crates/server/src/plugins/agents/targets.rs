//! What agent definitions refer to among machines and pools.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::model::RuntimePool;
use carrier_agents::pools::RuntimePools;
use carrier_agents::runners::Machines;
use carrier_agents::setup::access::AccessLimit;
use carrier_core::model::{AgentAddon, Caller, ServerSetting};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result, Value};

use super::ports::AppTokens;
use crate::app::{AgentTargets, RunnerTarget};

pub struct Targets {
    /// `None`: machines cannot be connected here.
    pub machines: Option<Arc<Machines>>,
    pub pools: Arc<RuntimePools>,
    pub stored_pools: Arc<dyn Repository<RuntimePool>>,
    pub github: Arc<AppTokens>,
}

#[async_trait]
impl AgentTargets for Targets {
    async fn runner(&self, caller: &Caller, id: &str) -> Result<Option<RunnerTarget>> {
        let Some(machines) = &self.machines else { return Ok(None) };
        match machines.get(caller, id).await {
            Ok(runner) => Ok(Some(RunnerTarget { id: runner.id, name: runner.name, agents: runner.agents })),
            Err(Error::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn pool_exists(&self, id: &str) -> Result<bool> {
        Ok(self.stored_pools.get(id).await?.is_some())
    }

    async fn agent_deleted(&self, id: &str) -> Result<()> {
        self.pools.forget_agent(id).await
    }

    async fn check_addons(&self, addons: &[AgentAddon]) -> Result<()> {
        for addon in addons {
            let AgentAddon::Mcp { servers, .. } = addon else { continue };
            for (name, setting) in servers {
                if let ServerSetting::Access(limit) = setting {
                    AccessLimit::parse(&Value::Object(limit.clone()))
                        .map_err(|why| Error::Invalid(format!("mcp.servers.{name}: {why}")))?;
                }
            }
        }
        Ok(())
    }

    async fn github_app_ready(&self) -> bool {
        self.github.ready().await
    }
}
