//! Workflows that come with integrations.
//!
//! An integration may bring step types of its own, whose workflows only its
//! administrators see, and a pack of default workflows. Each default workflow
//! is created once per scope; afterwards it belongs to its administrators,
//! who can edit, disable or delete it, and get it back with
//! [`IntegrationWorkflows::recreate`].

mod builtin;
mod catalogue;
mod pack;
mod privacy;
mod scopes;
mod servers;
pub mod setups;
mod system;

use std::sync::Arc;

use carrier_core::model::{AgentDefinition, Caller, Owned, Permission, Visibility, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, KeyValueStore, Repository};
use carrier_core::{json, Error, Result};
use chrono::Utc;
use serde::Serialize;
use uuid::Uuid;

pub use builtin::builtin_agents;
pub use pack::{Pack, PackDefinition, PackWorkflow};
pub use scopes::{IntegrationScopes, GLOBAL};
pub use system::{system_jobs, system_pack, SystemIntegration};

use crate::definition::{change_stored, Written};
use crate::registry::StepRegistry;

/// Key-value namespace of "this default workflow was created here once".
const SEEDED: &str = "integration_packs";

/// Where the marks of [`SEEDED`] belong to.
#[derive(Default)]
struct Marks {
    /// [`Repository::place`]; the keys of the database itself do not name it.
    place: Option<String>,
    /// The place was in use when marks did not name it: the marks without a
    /// place count for it too.
    adopted: bool,
}

impl Marks {
    fn key(&self, pack: &Pack, workflow: &PackWorkflow, scope: &str) -> String {
        let key = seed_key(pack, workflow, scope);
        self.place.as_ref().map_or_else(|| key.clone(), |place| format!("{place}:{key}"))
    }
}

pub struct Integration {
    pub scopes: Arc<dyn IntegrationScopes>,
    pub pack: Option<Pack>,
    /// What of the pack is installed on request, and how.
    pub offer: Option<setups::Offer>,
}

pub struct IntegrationDeps {
    pub registry: Arc<StepRegistry>,
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub values: Arc<dyn KeyValueStore>,
    pub access: Arc<dyn AccessPolicy>,
}

/// How a default workflow compares to its pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultState {
    Missing,
    Modified,
    Default,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DefaultWorkflow {
    pub default_key: String,
    pub workflow_id: Option<String>,
    pub state: DefaultState,
    pub enabled: bool,
    pub name: String,
    pub description: String,
    pub pack_version: String,
    pub installed_version: Option<String>,
    /// Created switched off, and nobody set it up or changed it yet.
    pub awaits_setup: bool,
    /// Where it is; one per server may be in another scope than was asked for.
    pub scope: String,
    /// There is one for all scopes on the same server.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub per_server: bool,
    /// Left-over copies of such a workflow in other scopes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub duplicates: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Recreated {
    /// Existed and were reset.
    pub recreated: Vec<String>,
    pub created: Vec<String>,
    /// Switched on because they took over work of one that was on and reset.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub switched_on: Vec<String>,
}

/// Creates, lists and restores the workflows of integrations.
pub struct IntegrationWorkflows {
    deps: IntegrationDeps,
    integrations: Vec<Integration>,
}

fn workflow_id(integration: &str, key: &str, scope: &str) -> String {
    let base = format!("{integration}-{key}");
    if scope == GLOBAL {
        base
    } else {
        format!("{base}--{scope}")
    }
}

/// Whether `stored` is the default workflow `key` of the pack.
fn ours(pack: &Pack, key: &str, stored: &WorkflowDefinition) -> bool {
    stored.managed_by.as_ref() == Some(&pack.managed_by()) && stored.default_key.as_deref() == Some(key)
}

fn state_of(pack: &Pack, workflow: &PackWorkflow, stored: Option<&WorkflowDefinition>) -> DefaultState {
    match stored.filter(|stored| ours(pack, &workflow.default_key, stored)) {
        None => DefaultState::Missing,
        Some(stored) => {
            let same_version = stored.pack_version.as_ref() == Some(&workflow.pack_version);
            if same_version && workflow.definition.is_in(stored) {
                DefaultState::Default
            } else {
                DefaultState::Modified
            }
        }
    }
}

/// Whether carrier created `stored` by itself and nobody touched it since. A
/// file may have been edited without going through carrier.
fn awaits_setup(pack: &Pack, workflow: &PackWorkflow, stored: &WorkflowDefinition) -> bool {
    let is_shipped = |shipped: &PackWorkflow| {
        shipped.default_key == workflow.default_key
            && stored.pack_version.as_ref() == Some(&shipped.pack_version)
            && shipped.definition.is_in(stored)
    };
    stored.awaits_setup && !stored.enabled && (is_shipped(workflow) || pack.earlier.iter().any(is_shipped))
}

fn default_workflow(
    pack: &Pack,
    workflow: &PackWorkflow,
    scope: &str,
    stored: Option<&WorkflowDefinition>,
) -> DefaultWorkflow {
    let state = state_of(pack, workflow, stored);
    let stored = stored.filter(|_| state != DefaultState::Missing);
    DefaultWorkflow {
        default_key: workflow.default_key.clone(),
        state,
        enabled: stored.is_some_and(|s| s.enabled),
        name: workflow.definition.name.clone(),
        description: workflow.definition.description.clone(),
        pack_version: workflow.pack_version.clone(),
        installed_version: stored.and_then(|s| s.pack_version.clone()),
        awaits_setup: stored.is_some_and(|s| awaits_setup(pack, workflow, s)),
        workflow_id: stored.map(|s| s.id.clone()),
        scope: scope.to_owned(),
        per_server: workflow.per_server,
        duplicates: Vec::new(),
    }
}

/// The workflow as its pack has it: shared with the team of its scope, else
/// private. An existing one keeps its switch, its owner, its grants, its
/// concurrency limit and its age.
fn build(pack: &Pack, workflow: &PackWorkflow, scope: &str, stored: Option<&WorkflowDefinition>) -> WorkflowDefinition {
    let definition = workflow.definition.clone();
    let team = (scope != GLOBAL).then(|| scope.to_owned());
    let mut ownership = stored.map(|s| s.ownership.clone()).unwrap_or_default();
    ownership.visibility = if team.is_some() { Visibility::Team } else { Visibility::Private };
    ownership.team_id = team;
    WorkflowDefinition {
        id: workflow_id(&pack.integration, &workflow.default_key, scope),
        name: definition.name,
        description: definition.description,
        steps: definition.steps,
        on_finish: definition.on_finish,
        ui: workflow.ui.clone(),
        readonly: false,
        enabled: stored.map_or(workflow.enabled, |s| s.enabled),
        use_meta_llm: definition.use_meta_llm,
        fail_on_quota: definition.fail_on_quota,
        use_storage: definition.use_storage,
        brain_access: definition.brain_access,
        brain_write_prefixes: definition.brain_write_prefixes,
        keep_runs: definition.keep_runs,
        max_concurrency: stored.and_then(|s| s.max_concurrency),
        approvers: stored.map(|s| s.approvers.clone()).unwrap_or_default(),
        integration: Some(pack.integration.clone()),
        managed_by: Some(pack.managed_by()),
        default_key: Some(workflow.default_key.clone()),
        pack_version: Some(workflow.pack_version.clone()),
        awaits_setup: stored.is_some_and(|s| s.awaits_setup),
        source: None,
        ownership,
        created_at: stored.map_or_else(Utc::now, |s| s.created_at),
        updated_at: Utc::now(),
    }
}

fn may_write(pack: &Pack, stored: Option<&WorkflowDefinition>) -> bool {
    let Some(foreign) = stored.filter(|s| s.managed_by.as_ref() != Some(&pack.managed_by())) else { return true };
    tracing::warn!(workflow = %foreign.id, "exists and is not managed by its integration's pack; left alone");
    false
}

impl IntegrationWorkflows {
    pub fn new(deps: IntegrationDeps, integrations: Vec<Integration>) -> Self {
        Self { deps, integrations }
    }

    fn integration(&self, name: &str) -> Result<&Integration> {
        let found = self.integrations.iter().find(|i| i.scopes.name() == name);
        found.ok_or_else(|| Error::NotFound(format!("Unknown integration '{name}'")))
    }

    fn require_manager(&self, caller: &Caller, integration: &str) -> Result<()> {
        if self.deps.access.can_manage_integration(caller, integration) {
            return Ok(());
        }
        Err(Error::Forbidden(format!("Only administrators of the {integration} integration may manage its workflows")))
    }

    async fn locate(&self, name: &str, team_id: Option<&str>) -> Result<(&Pack, String)> {
        let integration = self.integration(name)?;
        let no_pack = || Error::NotFound(format!("the {name} integration has no default workflows on this carrier"));
        let pack = integration.pack.as_ref().ok_or_else(no_pack)?;
        let scopes = &integration.scopes;
        let scope = scopes.configured_scope(team_id).await?.ok_or_else(|| {
            let place = team_id.map_or("this carrier".to_owned(), |id| format!("team {id} ({})", scopes.team_hint()));
            Error::Conflict(format!("the {} integration is not configured for {place}", scopes.label()))
        })?;
        Ok((pack, scope))
    }

    /// The default workflows of an integration in one scope and their state.
    pub async fn defaults(&self, caller: &Caller, name: &str, team_id: Option<&str>) -> Result<Vec<DefaultWorkflow>> {
        self.integration(name)?;
        self.require_manager(caller, name)?;
        let (pack, scope) = self.locate(name, team_id).await?;
        let beside = servers::beside(&*self.integration(name)?.scopes, &scope).await?;
        let mut rows = Vec::with_capacity(pack.workflows.len());
        for workflow in &pack.workflows {
            if workflow.per_server {
                let home = self.home(pack, workflow, &beside, &scope).await?;
                let row = default_workflow(pack, workflow, &home.scope, home.stored.as_ref());
                rows.push(DefaultWorkflow { duplicates: home.duplicates, ..row });
                continue;
            }
            let stored = self.deps.workflows.get(&workflow_id(name, &workflow.default_key, &scope)).await?;
            rows.push(default_workflow(pack, workflow, &scope, stored.as_ref()));
        }
        Ok(rows)
    }

    /// Reset every default workflow of a scope and create missing ones. Of a
    /// pack that is installed on request, only what is there is reset. One per
    /// server is reset only where it is.
    pub async fn recreate(&self, caller: &Caller, name: &str, team_id: Option<&str>) -> Result<Recreated> {
        self.integration(name)?;
        self.require_manager(caller, name)?;
        let (pack, scope) = self.locate(name, team_id).await?;
        let marks = if pack.on_request { Marks::default() } else { self.marks().await? };
        if !pack.on_request {
            self.ensure_agents(pack).await?;
        }
        let beside = servers::beside(&*self.integration(name)?.scopes, &scope).await?;
        let mut result = Recreated::default();
        // Those split from another one first: whether that is on is gone, once
        // it is reset.
        let (first, then): (Vec<_>, Vec<_>) = pack.workflows.iter().partition(|w| w.split_from.is_some());
        for workflow in first.into_iter().chain(then) {
            let mut takes_over = self.is_split_from_running(pack, workflow, &scope).await?;
            if workflow.per_server {
                let home = self.home(pack, workflow, &beside, &scope).await?;
                if home.scope != scope {
                    if takes_over {
                        self.switch_on(home.stored, &mut result).await?;
                    }
                    continue;
                }
                takes_over &= !home.stored.is_some_and(|stored| stored.enabled);
            }
            if !pack.on_request {
                self.mark_seeded(&marks, pack, workflow, &scope).await?;
            }
            let id = workflow_id(name, &workflow.default_key, &scope);
            // Grants and the switch are taken from the version that is replaced.
            let reset = |stored: Option<&WorkflowDefinition>| {
                let wanted = stored.is_some() || !pack.on_request;
                (wanted && may_write(pack, stored)).then(|| {
                    let new = build(pack, workflow, &scope, stored);
                    WorkflowDefinition { enabled: new.enabled || takes_over, ..new }
                })
            };
            let written = change_stored(&*self.deps.workflows, &id, reset).await?;
            if written == Written::Nothing {
                continue;
            }
            if takes_over {
                result.switched_on.push(id.clone());
            }
            if let Some(stored) = self.deps.workflows.get(&id).await? {
                self.open_agents(pack, &stored).await?;
            }
            match written {
                Written::Created => result.created.push(id),
                _ => result.recreated.push(id),
            }
        }
        Ok(result)
    }

    async fn switch_on(&self, workflow: Option<WorkflowDefinition>, result: &mut Recreated) -> Result<()> {
        let Some(WorkflowDefinition { id, .. }) = workflow else { return Ok(()) };
        let on = |stored: Option<&WorkflowDefinition>| {
            let stored = stored.filter(|stored| !stored.enabled)?;
            Some(WorkflowDefinition { enabled: true, updated_at: Utc::now(), ..stored.clone() })
        };
        if change_stored(&*self.deps.workflows, &id, on).await? == Written::Replaced {
            result.switched_on.push(id);
        }
        Ok(())
    }

    /// Create default workflows that were never created where their
    /// integration is configured. Call at start-up and after an integration
    /// was configured. Those of a pack that is installed on request are created
    /// switched off, and only where the deployment configured the integration.
    /// Best effort: problems are logged. Returns the new ids.
    pub async fn seed(&self) -> Vec<String> {
        self.narrow_installed().await;
        self.keep_builtin_agents().await;
        let mut created = Vec::new();
        let marks = match self.marks().await {
            Ok(marks) => marks,
            Err(error) => {
                tracing::error!(%error, "creating default workflows failed");
                return created;
            }
        };
        for Integration { scopes, pack, .. } in &self.integrations {
            let Some(pack) = pack else { continue };
            let places = async {
                if pack.on_request && !scopes.is_deployed().await? {
                    return Ok(Vec::new());
                }
                scopes.all_scopes().await
            };
            let places = places.await.unwrap_or_else(|error: Error| {
                tracing::warn!(integration = scopes.name(), %error, "where the integration is configured is unknown");
                Vec::new()
            });
            if let Err(error) = scopes.prepare().await {
                tracing::warn!(integration = scopes.name(), %error, "preparing its default workflows failed");
            }
            for scope in places {
                match self.seed_scope(&**scopes, &marks, pack, &scope).await {
                    Ok(ids) => created.extend(ids),
                    Err(error) => {
                        tracing::error!(integration = scopes.name(), scope, %error, "creating default workflows failed");
                    }
                }
            }
        }
        created
    }

    /// Call before anything is created: whether the place is adopted is
    /// decided, once for all replicas, by what is in it then.
    async fn marks(&self) -> Result<Marks> {
        let Some(place) = self.deps.workflows.place().await? else { return Ok(Marks::default()) };
        let mut known = self.deps.values.get(SEEDED, &place).await?;
        if known.is_none() {
            let adopted = self.deps.workflows.list().await?.iter().any(|w| w.managed_by.is_some() && !w.is_chat_work());
            self.deps.values.set_once(SEEDED, &place, json!({ "adopted": adopted, "at": Utc::now() }), None).await?;
            known = self.deps.values.get(SEEDED, &place).await?;
        }
        Ok(Marks { adopted: known.is_some_and(|known| known["adopted"] == true), place: Some(place) })
    }

    async fn seed_scope(
        &self,
        scopes: &dyn IntegrationScopes,
        marks: &Marks,
        pack: &Pack,
        scope: &str,
    ) -> Result<Vec<String>> {
        let mut created = Vec::new();
        for workflow in &pack.workflows {
            if !self.belongs_in(scopes, marks, pack, workflow, scope).await? {
                continue;
            }
            if !self.mark_seeded(marks, pack, workflow, scope).await? {
                continue;
            }
            if self.is_marked_without_place(marks, pack, workflow, scope).await? {
                continue;
            }
            let mut fresh = build(pack, workflow, scope, None);
            if pack.on_request {
                // Its agents come with the setup, which gives them an owner.
                (fresh.enabled, fresh.awaits_setup) = (false, true);
            } else if created.is_empty() {
                self.ensure_agents(pack).await?;
            }
            match self.deps.workflows.insert(&fresh).await {
                Ok(()) => {
                    self.open_agents(pack, &fresh).await?;
                    created.push(fresh.id);
                }
                // There already; a user's workflow may have the id.
                Err(Error::Conflict(_)) => {}
                Err(error) => {
                    self.deps.values.delete(SEEDED, &marks.key(pack, workflow, scope)).await?;
                    return Err(error);
                }
            }
        }
        Ok(created)
    }

    /// Whether this is the first time.
    async fn mark_seeded(&self, marks: &Marks, pack: &Pack, workflow: &PackWorkflow, scope: &str) -> Result<bool> {
        let marker = json!({ "pack_version": workflow.pack_version, "at": Utc::now() });
        self.deps.values.set_once(SEEDED, &marks.key(pack, workflow, scope), marker, None).await
    }

    /// Whether it was created in `scope` once.
    async fn is_marked(&self, marks: &Marks, pack: &Pack, workflow: &PackWorkflow, scope: &str) -> Result<bool> {
        let marked = self.deps.values.get(SEEDED, &marks.key(pack, workflow, scope)).await?.is_some();
        Ok(marked || self.is_marked_without_place(marks, pack, workflow, scope).await?)
    }

    async fn is_marked_without_place(
        &self,
        marks: &Marks,
        pack: &Pack,
        workflow: &PackWorkflow,
        scope: &str,
    ) -> Result<bool> {
        Ok(marks.adopted && self.deps.values.get(SEEDED, &seed_key(pack, workflow, scope)).await?.is_some())
    }

    async fn ensure_agents(&self, pack: &Pack) -> Result<()> {
        let now = Some(Utc::now());
        for agent in &pack.agents {
            let agent = AgentDefinition { created_at: now, updated_at: now, ..privacy::as_shipped(pack, agent) };
            match self.deps.agents.insert(&agent).await {
                // Never overwritten: an administrator chose its runtime.
                Ok(()) | Err(Error::Conflict(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// A copy the caller owns: switched off, and no longer managed by a pack,
    /// so that recreating never touches it.
    pub async fn duplicate(&self, caller: &Caller, id: &str, name: Option<&str>) -> Result<WorkflowDefinition> {
        caller.require(Permission::Write)?;
        let source = self.deps.workflows.get(id).await?.filter(|w| self.deps.access.can_see(caller, w));
        let source = source.ok_or_else(|| Error::NotFound(format!("Workflow '{id}' not found")))?;
        let base: String = source.id.split("--").next().unwrap_or_default().chars().take(80).collect();
        let suffix: String = Uuid::new_v4().simple().to_string().chars().take(6).collect();
        let original = if source.name.is_empty() { &source.id } else { &source.name };
        let name = name.map(str::trim).filter(|n| !n.is_empty());
        let mut copy = WorkflowDefinition {
            id: format!("{base}-copy-{suffix}"),
            name: name.map_or_else(|| format!("{original} (copy)"), str::to_owned),
            enabled: false,
            readonly: false,
            managed_by: None,
            default_key: None,
            pack_version: None,
            awaits_setup: false,
            source: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            ..source
        };
        copy.ownership.grants.clear();
        copy.ownership.owner_id = caller.subject().map(|s| s.id.clone());
        copy.ownership.owner_name = caller.subject().and_then(|s| s.name.clone());
        // It begins with the id of the original, which carrier may keep for itself.
        copy.check_new_id()?;
        self.deps.workflows.insert(&copy).await?;
        let from = self.integrations.iter().find(|i| copy.integration.as_deref() == Some(i.scopes.name()));
        if let Some(pack) = from.and_then(|integration| integration.pack.as_ref()) {
            self.open_agents(pack, &copy).await?;
        }
        Ok(copy)
    }
}

fn seed_key(pack: &Pack, workflow: &PackWorkflow, scope: &str) -> String {
    format!("{}:{scope}:{}", pack.integration, workflow.default_key)
}
