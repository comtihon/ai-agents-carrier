//! Statistics of what was used: who counts it, and the routes that show it.

mod routes;

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::model::{AgentTaskRecord, TaskStatus};
use carrier_core::model::{RunStatus, WorkflowDefinition};
use carrier_core::ports::{Repository, RunFilter, RunStore};
use carrier_core::{json, Object, Result};
use carrier_datasources::model::DataSourceDefinition;
use carrier_datasources::risk_of;
use carrier_integrations::pubsub::{events_of, EventDefinition};
use carrier_steps::scripts::ScriptDefinition;
use carrier_usage::{ActiveAgent, EventFacts, RunUsage, ScriptFacts, SourceFacts, Statistics, UsageSweep};

use crate::app::{Base, Extensions, Plugin};

/// Runs in progress that are looked at.
const ACTIVE_MAX: u32 = 1000;

/// Needs the catalog entries of the agents, whose runtimes it shows.
pub struct StatisticsPlugin;

/// The statistics, and the definitions they need more of than their access.
pub(super) struct StatisticsApi {
    statistics: Statistics,
    runs: Arc<dyn RunStore>,
    tasks: Arc<dyn Repository<AgentTaskRecord>>,
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
    sources: Arc<dyn Repository<DataSourceDefinition>>,
    scripts: Arc<dyn Repository<ScriptDefinition>>,
    events: Arc<dyn Repository<EventDefinition>>,
}

#[async_trait]
impl Plugin for StatisticsPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let store = &base.store;
        let api = StatisticsApi {
            statistics: Statistics::new(
                Arc::clone(&base.usage),
                Arc::clone(&base.catalog),
                Arc::clone(&base.directory),
            ),
            runs: store.runs(),
            tasks: store.repository(),
            workflows: Arc::clone(&base.workflows),
            sources: store.repository(),
            scripts: store.repository(),
            events: store.repository(),
        };
        Ok(Extensions {
            routes: routes::all(Arc::new(api), &base.settings.app.api_prefix),
            listeners: vec![Arc::new(RunUsage::new(Arc::clone(&base.usage)))],
            jobs: vec![Arc::new(UsageSweep::new(Arc::clone(&base.usage), store.runs()))],
            ..Extensions::default()
        })
    }
}

impl StatisticsApi {
    async fn unfinished(&self, include_jobs: bool) -> Result<Vec<carrier_core::ports::RunSummary>> {
        let statuses = RunStatus::INCOMPLETE.to_vec();
        let filter = RunFilter { statuses, include_jobs, limit: ACTIVE_MAX, ..RunFilter::default() };
        Ok(self.runs.list(&filter).await?.0)
    }

    /// The workflow of every run in progress.
    async fn active_runs(&self) -> Result<Vec<String>> {
        Ok(self.unfinished(false).await?.into_iter().map(|run| run.graph_id).collect())
    }

    /// Every agent at work. A task left open by a run that ended is none.
    async fn active_agents(&self) -> Result<Vec<ActiveAgent>> {
        let working =
            Object::from_iter([("status".to_owned(), json!(TaskStatus::Working)), ("closed".to_owned(), false.into())]);
        let (tasks, runs) = futures::try_join!(self.tasks.find(working), self.unfinished(true))?;
        let agents = tasks.into_iter().filter_map(|task| {
            let run = runs.iter().find(|run| run.id == task.run_id)?;
            Some(ActiveAgent { workflow_id: run.graph_id.clone(), agent_id: task.agent_id })
        });
        Ok(agents.collect())
    }

    async fn sources(&self) -> Result<Vec<SourceFacts>> {
        let facts = self.sources.list().await?.into_iter().map(|source| SourceFacts {
            kind: source.kind.as_str().to_owned(),
            risk: risk_of(&source),
            cluster: source.cluster(),
            cluster_override: source.cluster_override,
            id: source.id,
        });
        Ok(facts.collect())
    }

    async fn scripts(&self) -> Result<Vec<ScriptFacts>> {
        let scripts = self.scripts.list().await?.into_iter();
        Ok(scripts.map(|script| ScriptFacts { id: script.id, created_at: script.created_at }).collect())
    }

    async fn events(&self) -> Result<Vec<EventFacts>> {
        let (events, workflows) = futures::try_join!(self.events.list(), self.workflows.list())?;
        let triggers: Vec<(String, BTreeSet<String>)> =
            workflows.into_iter().map(|workflow| (events_of(&workflow), workflow.id)).map(|(e, w)| (w, e)).collect();
        let facts = events.into_iter().map(|event| {
            let connected = triggers.iter().filter(|(_, events)| events.contains(&event.id));
            EventFacts {
                workflows: connected.map(|(workflow, _)| workflow.clone()).collect(),
                id: event.id,
                name: event.name,
                topic: event.topic,
            }
        });
        Ok(facts.collect())
    }
}
