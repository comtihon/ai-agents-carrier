//! Where agents and integrations plug into the process.
//!
//! `carrier-server` knows neither. A [`Plugin`] gets everything that exists
//! before the step types do ([`Base`]) and returns what it adds
//! ([`Extensions`]). What nobody adds is answered by `absent`: with an error
//! that says so, never with an empty success.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use carrier_auth::access::Catalog;
use carrier_auth::directory::Directory;
use carrier_auth::identity::SenderCheck;
use carrier_auth::policy::AuthorizationPolicy;
use carrier_auth::service_identity::ServiceIdentities;
use carrier_auth::settings::{AdminSettings, SectionEntry};
use carrier_config::{Secrets, Settings};
use carrier_core::model::{AgentAddon, AgentDefinition, Caller, Visibility, WorkflowDefinition};
use carrier_core::ports::{
    AccessPolicy, AgentRuntime, BlobStore, CodingService, DataStreams, LlmProvider, MaintenanceJob, McpTools,
    Messaging, Publisher, Repository, RunListener, WorkspaceArchives,
};
use carrier_core::step::StepType;
use carrier_core::Result;
use carrier_net::HttpClient;
use carrier_steps::scripts::ScriptDefinition;
use carrier_store::Store;
use carrier_usage::Ledger;
use carrier_workflow::outputs::StepOutputs;
use carrier_workflow::packs::Integration;
use carrier_workflow::DeferredRuns;
use serde::Serialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::foundation::Google;
use super::Services;
use crate::http::{InProcess, Routes};

/// What exists before any step type, runtime or integration is built.
#[derive(Clone)]
pub struct Base {
    pub settings: Arc<Settings>,
    pub secrets: Arc<Secrets>,
    pub store: Store,
    pub workflows: Arc<dyn Repository<WorkflowDefinition>>,
    /// The id of every workflow stored or deleted from now on, whoever did it.
    pub workflow_changes: broadcast::Sender<String>,
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub blobs: Arc<dyn BlobStore>,
    pub streams: Arc<dyn DataStreams>,
    pub outputs: Arc<StepOutputs>,
    /// Refuses private addresses; for every URL a definition or user names.
    pub http: HttpClient,
    /// For addresses the deployment's configuration names, only.
    pub trusted: HttpClient,
    pub google: Option<Google>,
    pub identities: Arc<ServiceIdentities>,
    pub directory: Arc<Directory>,
    /// What the roles of a user allow.
    pub policy: Arc<AuthorizationPolicy>,
    pub catalog: Arc<Catalog>,
    pub access: Arc<dyn AccessPolicy>,
    /// Counts what is used, and adds it up.
    pub usage: Arc<Ledger>,
    /// What super admins set at run time; see [`Extensions::sections`].
    pub admin_settings: AdminSettings,
    /// Starts and resumes runs. Usable once the process is built.
    pub runs: Arc<DeferredRuns>,
    /// Enforces the sender binding of every grant.
    pub sender: Arc<SenderCheck>,
    /// Unique per process start: `host:pid:nonce`.
    pub instance_id: String,
}

/// A process as its handlers see it, for work that no request asked for.
pub struct Process {
    pub services: Arc<Services>,
    pub inside: InProcess,
}

/// State of an optional dependency, for `/health/<name>`. Never carries its
/// address or key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Health {
    /// `not_configured`, `unavailable` or `ok`.
    pub status: &'static str,
    pub detail: Option<String>,
}

#[async_trait]
pub trait Probe: Send + Sync {
    async fn health(&self) -> Health;
}

/// A machine an agent definition may name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerTarget {
    pub id: String,
    pub name: String,
    /// The ACP agents it offers.
    pub agents: Vec<String>,
}

/// What agent definitions refer to outside this crate.
#[async_trait]
pub trait AgentTargets: Send + Sync {
    /// `None` as well when the caller may not see it.
    async fn runner(&self, caller: &Caller, id: &str) -> Result<Option<RunnerTarget>>;
    /// Whether the pool exists. Whether the agent may use it is checked on
    /// save, like any reference.
    async fn pool_exists(&self, id: &str) -> Result<bool>;
    /// An agent definition was deleted: drop it from every pool.
    async fn agent_deleted(&self, id: &str) -> Result<()>;
    /// Refuse an access level its MCP server does not have.
    async fn check_addons(&self, addons: &[AgentAddon]) -> Result<()>;
    /// Whether installation tokens of the GitHub App can be minted, for tools
    /// that get one.
    async fn github_app_ready(&self) -> bool;
}

/// The definition repositories, which have a say when an item synced from one
/// is changed here.
#[async_trait]
pub trait ManagedItems: Send + Sync {
    /// Called once everything else that can refuse the change was checked.
    /// `visibility` is the one the request asks for. True when the repository
    /// has the change now, which cannot be taken back.
    async fn saving_agent(
        &self,
        caller: &Caller,
        stored: &AgentDefinition,
        new: &mut AgentDefinition,
        visibility: Option<Visibility>,
    ) -> Result<bool>;
    async fn deleting_agent(&self, caller: &Caller, stored: &AgentDefinition) -> Result<()>;
    async fn saving_workflow(
        &self,
        caller: &Caller,
        stored: &WorkflowDefinition,
        new: &mut WorkflowDefinition,
        visibility: Option<Visibility>,
    ) -> Result<bool>;
    async fn deleting_workflow(&self, caller: &Caller, stored: &WorkflowDefinition) -> Result<()>;
    async fn saving_script(
        &self,
        caller: &Caller,
        stored: &ScriptDefinition,
        new: &mut ScriptDefinition,
        visibility: Option<Visibility>,
    ) -> Result<bool> {
        let _ = (caller, stored, new, visibility);
        Ok(false)
    }
    async fn deleting_script(&self, caller: &Caller, stored: &ScriptDefinition) -> Result<()> {
        let _ = (caller, stored);
        Ok(())
    }
}

/// Work that runs on every replica for as long as the process does, e.g. a
/// subscription. Anything periodic is a [`MaintenanceJob`] instead.
#[async_trait]
pub trait Background: Send + Sync {
    async fn run(&self, stop: CancellationToken);
}

/// A change of stored data that this version needs.
#[async_trait]
pub trait Upgrade: Send + Sync {
    /// Called on every start before anything runs, by several replicas at once
    /// and beside ones of the version before. The process does not start
    /// without it.
    async fn upgrade(&self) -> Result<()>;
}

/// Work that goes on beside the runs and has to outlive them when the process
/// stops or hands over to its successor.
#[async_trait]
pub trait Closing: Send + Sync {
    /// Called once the run service has let go of every run. May be called
    /// twice.
    async fn close(&self);
}

/// What one plugin adds.
#[derive(Default)]
pub struct Extensions {
    pub llms: Option<Arc<dyn LlmProvider>>,
    pub mcp: Option<Arc<dyn McpTools>>,
    pub chats: Vec<Arc<dyn Messaging>>,
    pub publisher: Option<Arc<dyn Publisher>>,
    pub coding: Option<Arc<dyn CodingService>>,
    pub workspaces: Option<Arc<dyn WorkspaceArchives>>,
    pub step_types: Vec<Arc<dyn StepType>>,
    pub runtimes: Vec<Arc<dyn AgentRuntime>>,
    pub listeners: Vec<Arc<dyn RunListener>>,
    pub jobs: Vec<Arc<dyn MaintenanceJob>>,
    pub integrations: Vec<Integration>,
    pub targets: Option<Arc<dyn AgentTargets>>,
    pub managed: Option<Arc<dyn ManagedItems>>,
    /// By the name in `/health/<name>`.
    pub probes: BTreeMap<&'static str, Arc<dyn Probe>>,
    /// Served beside the built-in ones; a path taken twice fails the build.
    pub routes: Routes,
    /// Areas of settings super admins may change at run time.
    pub sections: Vec<SectionEntry>,
    pub background: Vec<Arc<dyn Background>>,
    pub upgrades: Vec<Arc<dyn Upgrade>>,
    pub closing: Vec<Arc<dyn Closing>>,
}

impl Extensions {
    /// Lists are joined. Of the single services the first one given wins.
    pub(super) fn join(mut self, other: Self) -> Self {
        self.chats.extend(other.chats);
        self.step_types.extend(other.step_types);
        self.runtimes.extend(other.runtimes);
        self.listeners.extend(other.listeners);
        self.jobs.extend(other.jobs);
        self.integrations.extend(other.integrations);
        self.probes.extend(other.probes);
        self.sections.extend(other.sections);
        self.background.extend(other.background);
        self.upgrades.extend(other.upgrades);
        self.closing.extend(other.closing);
        Self {
            llms: self.llms.or(other.llms),
            mcp: self.mcp.or(other.mcp),
            publisher: self.publisher.or(other.publisher),
            coding: self.coding.or(other.coding),
            workspaces: self.workspaces.or(other.workspaces),
            targets: self.targets.or(other.targets),
            managed: self.managed.or(other.managed),
            routes: self.routes.merge(other.routes),
            ..self
        }
    }
}

/// A part of carrier this crate does not know: agents, one integration, the
/// fakes of a test.
#[async_trait]
pub trait Plugin: Send + Sync {
    /// Include definition types of its own in access control (runners, pools,
    /// events), before anything uses the catalog.
    fn catalog(&self, catalog: Catalog, store: &Store) -> Catalog {
        let _ = store;
        catalog
    }

    async fn extend(&self, base: &Base) -> Result<Extensions>;

    /// Everything is built and nothing runs yet. For what needs a service that
    /// itself needs the step types. Do not keep `services`: they own what
    /// [`Self::extend`] returned.
    fn connect(&self, services: &Services) -> Result<()> {
        let _ = services;
        Ok(())
    }

    /// Like [`Self::connect`], for background work that uses the services like
    /// a request does. They are gone when the process ends.
    fn serve(&self, process: &Weak<Process>) {
        let _ = process;
    }
}
