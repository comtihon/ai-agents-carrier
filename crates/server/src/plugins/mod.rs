//! The parts of carrier that plug into the process, and what they hand each
//! other.
//!
//! Plugins are extended in the order of [`all`]. A plugin that has something
//! for a later one puts it into the [`Links`] they share; a later plugin that
//! finds nothing there works without, and says so where it matters.

pub mod agents;
pub mod apps;
pub mod autoclean;
pub mod chat;
pub mod chat_sessions;
pub mod dynamic;
pub mod integrations;
pub mod management;
mod python_json;
pub mod statistics;

use std::sync::{Arc, OnceLock};

use carrier_agents::default_agent::OwnerRuntimes;
use carrier_agents::ports::KnownMachines;
use carrier_agents::runners::RunnerHub;
use carrier_agents::step::QueuedExecutor;
use carrier_auth::directory::Directory;
use carrier_auth::policy::AuthorizationPolicy;
use carrier_core::model::{Caller, Permission};
use carrier_core::ports::{LlmProvider, Messaging, Notifier, Publisher, RunListener};
use carrier_core::{Error, Result};
use carrier_integrations::gbrain::Brains;
use carrier_integrations::github::GitHub;
use carrier_integrations::llm::{LlmClients, LlmEndpoint};
use carrier_integrations::mcp::McpServers;
use carrier_integrations::pubsub::Subscriber;

use crate::app::Plugin;

/// What agents use of the integrations.
#[derive(Clone, Default)]
pub struct AgentSupport {
    pub llms: Option<Arc<dyn LlmProvider>>,
    /// Where questions of agents are posted.
    pub chat: Option<Arc<dyn Messaging>>,
    pub publisher: Option<Arc<dyn Publisher>>,
    pub github: Option<Arc<GitHub>>,
    pub brains: Option<Arc<Brains>>,
    /// Machines the definition repositories approve.
    pub known_machines: Option<Arc<dyn KnownMachines>>,
    /// What the credential broker forwards to.
    pub upstreams: Option<Upstreams>,
}

/// The services agents reach through carrier's proxies.
#[derive(Clone)]
pub struct Upstreams {
    /// The same instance carrier's own steps use: a stdio server is one
    /// process.
    pub mcp: McpServers,
    /// `LLM_INTEGRATIONS` only: a native provider is not brokered.
    pub llms: Vec<LlmEndpoint>,
    pub clients: LlmClients,
}

/// What dynamic steps use of the agents.
#[derive(Clone)]
pub struct AgentParts {
    /// Lets one agent work. The same one agent steps use, so that slots and
    /// quota are counted once.
    pub executor: QueuedExecutor,
    /// Finds the runtime of the built-in agent.
    pub owners: OwnerRuntimes,
    pub hub: Arc<RunnerHub>,
    pub notifier: Arc<dyn Notifier>,
    /// Frees what the agents of a run held; to be told about every attempt
    /// that is a run of its own.
    pub cleanup: Arc<dyn RunListener>,
}

/// Set once by the plugin that has it, read by those after it.
#[derive(Default)]
pub struct Links {
    /// From the integrations.
    pub support: OnceLock<AgentSupport>,
    /// From the integrations, with Pub/Sub switched on.
    pub subscriber: OnceLock<Arc<Subscriber>>,
    /// From the agents.
    pub agents: OnceLock<AgentParts>,
}

/// Somebody who is not here, with what they may do as far as carrier knows:
/// their team and visibility of now, and the roles of their last request.
/// `None`: everybody, without authentication. Refused without `needed`.
pub(crate) async fn absent_caller(
    directory: &Directory,
    policy: &AuthorizationPolicy,
    user: Option<&str>,
    needed: Permission,
) -> Result<Caller> {
    let Some(id) = user else { return Ok(Caller::System) };
    let subject = directory.absent(id).await?;
    let mut subject = subject.ok_or_else(|| Error::Forbidden("carrier does not know the user any more".into()))?;
    // The settings may say something else about the roles by now.
    let verdict = policy.evaluate(&subject.roles);
    subject.is_super_admin = verdict.strict.contains(&Permission::SuperAdmin);
    let caller = Caller::User { subject, permissions: verdict.permissions };
    caller.require(needed)?;
    Ok(caller)
}

/// Every plugin of the `carrier` program, in the order they build on each
/// other: integrations, agents, whatever uses agents.
pub fn all() -> Vec<Box<dyn Plugin>> {
    let links = Arc::new(Links::default());
    let toolbox = Arc::new(management::Toolbox::default());
    vec![
        Box::new(integrations::IntegrationsPlugin::new(Arc::clone(&links))),
        Box::new(agents::AgentsPlugin::new(Arc::clone(&links))),
        Box::new(dynamic::DynamicPlugin::new(Arc::clone(&links))),
        Box::new(chat_sessions::ChatSessionsPlugin::new(Arc::clone(&toolbox), Arc::clone(&links))),
        Box::new(apps::AppsPlugin::new(Arc::clone(&links))),
        // Until something records the use of scripts and agents.
        Box::new(autoclean::AutocleanPlugin::default()),
        Box::new(management::ManagementPlugin::new(Arc::clone(&toolbox), Arc::clone(&links))),
        Box::new(chat::ChatPlugin::new(toolbox, links)),
        Box::new(statistics::StatisticsPlugin),
    ]
}
