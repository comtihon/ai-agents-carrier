//! Definition repositories. They check workflows like the API does, which
//! takes the step types; so everything that needs them earlier holds a
//! [`Repos`], which is filled once the process is built.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use carrier_agents::model::Runner;
use carrier_agents::ports::KnownMachines;
use carrier_core::model::{AgentDefinition, Caller, ResourceKind, Visibility, WorkflowDefinition};
use carrier_core::ports::MaintenanceJob;
use carrier_core::{Error, Object, Result, Value};
use carrier_integrations::repos::{DefinitionRepos, ItemFollower, Items, RepoObserver, ReposDeps, SyncReposJob};
use carrier_integrations::shared::claims::Claims;
use carrier_steps::scripts::ScriptDefinition;
use carrier_workflow::Scheduler;

use super::{deployment, secrets};
use crate::app::{AgentTargets, Base, ManagedItems, Services};
use crate::plugins::Links;

/// Stays empty where `DEFINITION_REPOS_ENABLED` is off.
#[derive(Clone, Default)]
pub(super) struct Repos(Arc<OnceLock<Arc<DefinitionRepos>>>);

impl Repos {
    pub(super) fn connect(&self, base: &Base, services: &Services, links: &Arc<Links>) {
        if !base.settings.definition_repos.enabled {
            return;
        }
        let store = &base.store;
        let follower = Follower {
            scheduler: Arc::clone(&services.scheduler),
            targets: Arc::clone(&services.targets),
            links: Arc::clone(links),
        };
        let deps = ReposDeps {
            repos: store.repository(),
            records: store.repository(),
            changes: store.repository(),
            items: Items {
                agents: Arc::clone(&base.agents),
                scripts: store.repository(),
                workflows: Arc::clone(&base.workflows),
                pools: store.repository(),
                runners: store.repository(),
                catalog: Arc::clone(&base.catalog),
                preparation: services.definitions.clone(),
                follower: Arc::new(follower),
            },
            teams: store.repository(),
            leases: store.leases(),
            claims: Claims::new(store.key_values(), "definition_repos"),
            vault: secrets::vault(base, base.settings.definition_repos.secret_kms_key.as_deref()),
            config_secrets: secrets::forwardable(base),
            github: links.support.get().and_then(|support| support.github.clone()),
        };
        let repos = Arc::new(DefinitionRepos::new(deployment::repos(&base.settings), deps));
        base.catalog.observe(Arc::new(RepoObserver::new(&repos)));
        let _ = self.0.set(repos);
    }

    pub(super) fn get(&self) -> Result<&Arc<DefinitionRepos>> {
        self.0.get().ok_or_else(|| Error::NotFound("Definition repositories are not enabled on this carrier".into()))
    }
}

#[async_trait]
impl KnownMachines for Repos {
    async fn find(&self, thumbprint: &str) -> Result<Option<Runner>> {
        match self.0.get() {
            Some(repos) => repos.find(thumbprint).await,
            None => Ok(None),
        }
    }
}

/// Without the repositories an item that came from one is an ordinary one.
#[async_trait]
impl ManagedItems for Repos {
    async fn saving_agent(
        &self,
        caller: &Caller,
        stored: &AgentDefinition,
        new: &mut AgentDefinition,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        match self.0.get() {
            Some(repos) => repos.before_save(caller, stored, new, visibility).await,
            None => Ok(false),
        }
    }

    async fn deleting_agent(&self, caller: &Caller, stored: &AgentDefinition) -> Result<()> {
        match self.0.get() {
            Some(repos) => repos.before_delete(caller, stored).await,
            None => Ok(()),
        }
    }

    async fn saving_workflow(
        &self,
        caller: &Caller,
        stored: &WorkflowDefinition,
        new: &mut WorkflowDefinition,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        match self.0.get() {
            Some(repos) => repos.before_save(caller, stored, new, visibility).await,
            None => Ok(false),
        }
    }

    async fn deleting_workflow(&self, caller: &Caller, stored: &WorkflowDefinition) -> Result<()> {
        match self.0.get() {
            Some(repos) => repos.before_delete(caller, stored).await,
            None => Ok(()),
        }
    }

    async fn saving_script(
        &self,
        caller: &Caller,
        stored: &ScriptDefinition,
        new: &mut ScriptDefinition,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        match self.0.get() {
            Some(repos) => repos.before_save(caller, stored, new, visibility).await,
            None => Ok(false),
        }
    }

    async fn deleting_script(&self, caller: &Caller, stored: &ScriptDefinition) -> Result<()> {
        match self.0.get() {
            Some(repos) => repos.before_delete(caller, stored).await,
            None => Ok(()),
        }
    }
}

/// Fetches the repositories that are due.
pub(super) struct SyncJob(pub Repos);

#[async_trait]
impl MaintenanceJob for SyncJob {
    fn name(&self) -> &'static str {
        "definition_repos.sync"
    }

    fn description(&self) -> &'static str {
        "Fetches the definition repositories that are due and applies what changed in them."
    }

    async fn run(&self, params: Object) -> Result<Value> {
        SyncReposJob::new(Arc::clone(self.0.get()?)).run(params).await
    }
}

/// What a sync that changed an item sets off in this process. Pub/Sub
/// subscriptions follow the stored workflows by themselves.
struct Follower {
    scheduler: Arc<Scheduler>,
    targets: Arc<dyn AgentTargets>,
    links: Arc<Links>,
}

#[async_trait]
impl ItemFollower for Follower {
    async fn workflow_saved(&self, _: &WorkflowDefinition) {
        self.scheduler.workflows_changed();
    }

    async fn deleted(&self, kind: ResourceKind, id: &str) {
        match kind {
            ResourceKind::Workflow => self.scheduler.workflows_changed(),
            ResourceKind::Agent => {
                if let Err(error) = self.targets.agent_deleted(id).await {
                    tracing::error!(agent = id, %error, "a deleted agent could not be taken out of its pools");
                }
            }
            ResourceKind::Runner => {
                if let Some(agents) = self.links.agents.get() {
                    agents.hub.revoke(id);
                }
            }
            _ => {}
        }
    }
}
