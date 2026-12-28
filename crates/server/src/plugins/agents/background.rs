//! What a replica does for agents from its start to its end.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::default_agent::ensure_default_agent;
use carrier_agents::runners::RunnerHub;
use carrier_core::model::AgentDefinition;
use carrier_core::ports::Repository;
use tokio_util::sync::CancellationToken;

use crate::app::Background;

const RETRY: Duration = Duration::from_secs(10);

pub struct Presence {
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub hub: Arc<RunnerHub>,
}

#[async_trait]
impl Background for Presence {
    async fn run(&self, stop: CancellationToken) {
        let seed = async {
            while let Err(error) = ensure_default_agent(&*self.agents).await {
                tracing::error!(%error, "the built-in agent could not be written, trying again");
                tokio::time::sleep(RETRY).await;
            }
        };
        let _ = stop.run_until_cancelled(seed).await;
        stop.cancelled().await;
        // The machines connect to the next process while this one ends.
        self.hub.retire();
    }
}
