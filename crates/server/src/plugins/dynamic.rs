//! The `dynamic` step: agents under a plan that a model makes.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::{Error, Result};
use carrier_dynamic::{DeployedAgents, Dynamic, DynamicDeps, Pace, Planner};

use super::{agents, Links};
use crate::app::{Base, Closing, Extensions, Plugin};

/// Extended after the agents, whose executor it uses.
pub struct DynamicPlugin {
    links: Arc<Links>,
    pace: Pace,
}

impl DynamicPlugin {
    pub fn new(links: Arc<Links>) -> Self {
        Self::paced(links, Pace::default())
    }

    /// `pace.lease` is not used: jobs are reserved for as long as runs are,
    /// `RUN_LEASE_TTL_S`.
    pub fn paced(links: Arc<Links>, pace: Pace) -> Self {
        Self { links, pace }
    }
}

struct Jobs(Dynamic);

#[async_trait]
impl Closing for Jobs {
    async fn close(&self) {
        self.0.shut_down().await;
    }
}

#[async_trait]
impl Plugin for DynamicPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let missing = || Error::internal("the dynamic step needs the agents plugin before it");
        let parts = self.links.agents.get().cloned().ok_or_else(missing)?;
        let support = self.links.support.get().cloned().unwrap_or_default();
        let meta = &base.settings.llm;
        // The step waits for quota itself, with the places of all its jobs in
        // the name of its run: so the jobs use the executor without the queue.
        let (executor, queue) = (parts.executor.agents, parts.executor.queue);
        let dynamic = Dynamic::new(DynamicDeps {
            runs: base.store.runs(),
            tokens: base.store.repository(),
            agents: Arc::clone(&executor.agents),
            runners: Arc::clone(&executor.runners),
            planner: Planner {
                llms: agents::llms(&support),
                provider: meta.meta_provider.clone(),
                model: Some(meta.meta_model.clone()),
            },
            queue,
            limits: executor.desk.limits.clone(),
            notifier: parts.notifier,
            owners: Some(parts.owners),
            instance: base.instance_id.clone(),
            pace: Pace { lease: base.settings.run_ownership.lease_ttl, ..self.pace },
            workers: Arc::new(DeployedAgents { executor, cleanup: vec![parts.cleanup] }),
        });
        Ok(Extensions {
            listeners: vec![dynamic.listener()],
            step_types: vec![Arc::new(dynamic.clone())],
            closing: vec![Arc::new(Jobs(dynamic))],
            ..Extensions::default()
        })
    }
}
