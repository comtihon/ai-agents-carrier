//! The composition root: every service of the process, built once.

mod absent;
mod announced;
mod approvals;
mod build;
mod execution;
pub mod extensions;
mod foundation;
pub(crate) mod reporting;
mod run_jobs;
mod upgrades;
mod vault;

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_auth::access::Scoped;
use carrier_auth::directory::Directory;
use carrier_auth::identity::SenderCheck;
use carrier_auth::login::LoginService;
use carrier_auth::service_identity::ServiceIdentities;
use carrier_auth::settings::{AdminSettings, SettingsDesk};
use carrier_auth::teams::Teams;
use carrier_auth::Authenticator;
use carrier_config::{Secrets, Settings};
use carrier_core::model::{AgentDefinition, WorkflowDefinition};
use carrier_core::ports::{BlobStore, LlmProvider, McpTools, Messaging, Repository, RunStore};
use carrier_datasources::service::{AgentTools, DataSourceService};
use carrier_steps::approvals::{ApprovalDesk, ApprovalService};
use carrier_steps::artifacts::DataArtifacts;
use carrier_steps::scripts::ScriptDefinition;
use carrier_store::Store;
use carrier_workflow::instance::InstanceTakeover;
use carrier_workflow::outputs::StepOutputs;
use carrier_workflow::packs::IntegrationWorkflows;
use carrier_workflow::{Definitions, RunService, Scheduler};

use crate::drafts::Drafts;
use crate::stars::Stars;

pub(crate) use absent::NoLlms;
pub use approvals::reviewer;
pub use execution::{shutdown_signal, Running};
pub use extensions::{
    AgentTargets, Background, Base, Closing, Extensions, Health, ManagedItems, Plugin, Probe, Process, RunnerTarget,
    Upgrade,
};
pub use foundation::{Foundation, Google};

/// What handlers and MCP tools work with.
pub struct Services {
    pub settings: Settings,
    pub secrets: Arc<Secrets>,
    pub store: Store,
    pub authenticator: Authenticator,
    pub sender: Arc<SenderCheck>,
    pub identities: Arc<ServiceIdentities>,
    pub directory: Arc<Directory>,
    pub teams: Teams,
    pub login: Arc<LoginService>,
    /// Read by whatever they apply to.
    pub admin_settings: AdminSettings,
    /// Shown to and changed by super admins.
    pub settings_desk: SettingsDesk,
    pub stars: Stars,
    pub drafts: Drafts,
    pub catalog: Arc<carrier_auth::access::Catalog>,
    /// Counts what is used, and adds it up.
    pub usage: Arc<carrier_usage::Ledger>,
    /// The definitions as stored, for reads that answer to no caller
    /// (webhooks). Everything else goes through [`Scoped`].
    pub stored_workflows: Arc<dyn Repository<WorkflowDefinition>>,
    pub workflows: Scoped<WorkflowDefinition>,
    pub agents: Scoped<AgentDefinition>,
    pub scripts: Scoped<ScriptDefinition>,
    pub targets: Arc<dyn AgentTargets>,
    pub managed: Arc<dyn ManagedItems>,
    pub definitions: Definitions,
    pub integrations: IntegrationWorkflows,
    pub runs: Arc<RunService>,
    /// For listings; a single run goes through [`Self::runs`], which checks
    /// who may see it.
    pub run_store: Arc<dyn RunStore>,
    pub outputs: Arc<StepOutputs>,
    pub blobs: Arc<dyn BlobStore>,
    pub artifacts: Arc<DataArtifacts>,
    pub approvals: Arc<ApprovalService>,
    pub desk: Arc<ApprovalDesk>,
    pub sources: DataSourceService,
    pub source_tools: AgentTools,
    /// See [`Foundation::datasources_key_unusable`].
    pub datasources_key_unusable: bool,
    pub scheduler: Arc<Scheduler>,
    /// Names of the jobs `maintenance` steps can run here.
    pub maintenance_jobs: Vec<&'static str>,
    pub llms: Arc<dyn LlmProvider>,
    /// The tools of the connected MCP servers.
    pub mcp: Arc<dyn McpTools>,
    pub chats: Vec<Arc<dyn Messaging>>,
    pub probes: BTreeMap<&'static str, Arc<dyn Probe>>,
    /// `None`: this process executes from the start.
    pub takeover: Option<Arc<InstanceTakeover>>,
}

/// A carrier process that is built but not started.
pub struct App {
    pub services: Arc<Services>,
    /// Kept for the plugins, which only have a weak reference.
    process: Arc<Process>,
    router: axum::Router,
    routes: Vec<crate::http::RouteInfo>,
    execution: Arc<execution::Execution>,
    background: Vec<Arc<dyn Background>>,
    upgrades: Vec<Arc<dyn Upgrade>>,
}

impl App {
    /// The HTTP API with every layer, also usable without a socket.
    pub fn router(&self) -> axum::Router {
        self.router.clone()
    }

    /// Every route, as declared.
    pub fn routes(&self) -> &[crate::http::RouteInfo] {
        &self.routes
    }
}
