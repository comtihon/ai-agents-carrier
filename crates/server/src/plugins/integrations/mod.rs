//! GitHub, Sentry, gbrain, Slack, Pub/Sub, LLM providers, MCP servers and
//! definition repositories: `carrier-integrations`, configured from the
//! settings and served over HTTP.

mod deployment;
mod repos;
mod routes;
mod scopes;
mod secrets;
mod subscription;
mod sweep;
mod tools;
mod workspaces;

use std::path::Path;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use carrier_core::ports::{MaintenanceJob, McpTools, Messaging, Publisher, WorkspaceArchives};
use carrier_core::step::StepType;
use carrier_core::Result;
use carrier_integrations::gbrain::{
    BrainCallStep, BrainDeps, BrainEvents, BrainMaintenanceStep, BrainNextItemStep, Brains, PollEventsJob, ServerJobs,
    ServerJobsDeps, GBRAIN_TRIGGER,
};
use carrier_integrations::git::GitStep;
use carrier_integrations::github::setups::{self, GitHubScopes, GitHubSetups};
use carrier_integrations::github::{
    GitHub, GitHubDeps, GitHubStep, GitHubTrigger, MergeQueueJob, ReconcileJob, ReleaseClaimsJob, Router, WaitChecksJob,
};
use carrier_integrations::llm::{LlmClients, LlmEndpoint, Llms};
use carrier_integrations::mcp::{McpDeps, McpRegistry, McpServers};
use carrier_integrations::openhands::OpenHands;
use carrier_integrations::pubsub::{Events, PubsubClient, Subscriber, PUBSUB_API};
use carrier_integrations::sentry::{Sentry, SentryDeps, SentryDispatcher, SentryStep, SENTRY_TRIGGER};
use carrier_integrations::shared::http::{Health as Verdict, Status};
use carrier_integrations::shared::settings::Clients;
use carrier_integrations::slack::{Slack, SlackInbound};
use carrier_steps::Effects;
use carrier_workflow::instance::InstanceTakeover;
use carrier_workflow::packs::{Integration, IntegrationScopes, Pack};

use self::repos::{Repos, SyncJob};
use self::scopes::{BrainScopes, SentryScopes};
use self::subscription::Subscription;
use self::sweep::BudgetedSweep;
use self::tools::Tools;
use self::workspaces::Workspaces;
use super::{AgentSupport, Links, Upstreams};
use crate::app::{Background, Base, Extensions, Health, Plugin, Probe, Services};

/// Services whose address no setting changes.
#[derive(Clone)]
pub struct Endpoints {
    pub pubsub: String,
    /// `None`: Slack, once it has a bot token.
    pub chat: Option<Arc<dyn Messaging>>,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self { pubsub: PUBSUB_API.into(), chat: None }
    }
}

/// See the module.
pub struct IntegrationsPlugin {
    links: Arc<Links>,
    endpoints: Endpoints,
    repos: Repos,
    base: OnceLock<Base>,
    takeover: Arc<OnceLock<Option<Arc<InstanceTakeover>>>>,
}

/// What the routes work with.
struct Parts {
    mcp: McpServers,
    tools: Arc<McpRegistry>,
    github: Arc<GitHub>,
    router: Arc<Router>,
    sentry: Arc<Sentry>,
    dispatcher: SentryDispatcher,
    brains: Arc<Brains>,
    server_jobs: Arc<ServerJobs>,
    brain_events: Arc<BrainEvents>,
    events: Events,
    chat: Option<Arc<dyn Messaging>>,
    slack: SlackInbound,
    repos: Repos,
}

impl IntegrationsPlugin {
    pub fn new(links: Arc<Links>) -> Self {
        Self::with(links, Endpoints::default())
    }

    /// For tests, which stand in for Google and Slack.
    pub fn with(links: Arc<Links>, endpoints: Endpoints) -> Self {
        Self { links, endpoints, repos: Repos::default(), base: OnceLock::new(), takeover: Arc::default() }
    }

    fn parts(&self, base: &Base) -> Result<Parts> {
        let (settings, store) = (&base.settings, &base.store);
        let clients = Clients { trusted: base.trusted.clone(), guarded: base.http.clone() };
        let github = Arc::new(GitHub::new(
            deployment::github(settings),
            GitHubDeps {
                settings: Some(store.repository()),
                installations: store.repository(),
                claims: store.key_values(),
                vault: secrets::vault(base, settings.github.secret_kms_key.as_deref()),
                clients: clients.clone(),
                gcp: base.google.as_ref().map(|google| google.client.clone()),
            },
        ));
        let router = Router::new(
            Arc::clone(&github),
            store.runs(),
            Arc::clone(&base.runs) as _,
            deployment::github_router(settings),
        );
        let sentry = Sentry::new(
            deployment::sentry(settings),
            SentryDeps {
                settings: Some(store.repository()),
                vault: secrets::vault(base, settings.sentry.secret_kms_key.as_deref()),
                clients: clients.clone(),
            },
        );
        let dispatcher = SentryDispatcher::new(
            Arc::clone(&base.workflows),
            Arc::clone(&base.runs) as _,
            store.key_values(),
            settings.sentry.dedup_window,
        );
        let brains = Arc::new(Brains::new(
            deployment::brains(settings),
            BrainDeps {
                settings: Some(store.repository()),
                teams: store.repository(),
                vault: secrets::vault(base, None),
                clients,
                egress: deployment::egress(settings),
            },
        )?);
        let server_jobs = Arc::new(ServerJobs::new(ServerJobsDeps {
            brains: Arc::clone(&brains),
            values: store.key_values(),
            leases: store.leases(),
            runs: store.runs(),
            workflows: Arc::clone(&base.workflows),
        }));
        let brain_events = BrainEvents::new(
            Arc::clone(&server_jobs),
            Arc::clone(&base.workflows),
            Arc::clone(&base.runs) as _,
            store.key_values(),
        );
        let mcp = McpServers::new(
            settings.mcp_integrations(),
            McpDeps {
                http: base.trusted.clone(),
                secrets: Arc::clone(&base.secrets) as _,
                github: Some(Arc::clone(&github)),
            },
        );
        let signing_secret = settings.slack.signing_secret.as_ref().map_or("", |secret| secret.expose());
        let has_bot = self.endpoints.chat.is_some() || settings.slack.bot_token.is_some();
        // Without a token there is nobody to tell, and the steps say so.
        let slack = || -> Option<Arc<dyn Messaging>> {
            settings.slack.bot_token.as_ref()?;
            Some(Arc::new(Slack::new(base.trusted.clone(), Arc::clone(&base.secrets) as _)))
        };
        Ok(Parts {
            tools: Arc::new(McpRegistry::new(mcp.clone())),
            mcp,
            router: Arc::new(router),
            github,
            sentry: Arc::new(sentry),
            dispatcher,
            brains,
            server_jobs,
            brain_events: Arc::new(brain_events),
            events: Events::new(store.repository(), store.repository()),
            chat: self.endpoints.chat.clone().or_else(slack),
            slack: SlackInbound::new(signing_secret, has_bot),
            repos: self.repos.clone(),
        })
    }

    /// Publishing and subscribing. Off unless the deployment asks for it:
    /// without a project every message would fail.
    fn pubsub(&self, base: &Base) -> Option<(Arc<dyn Publisher>, Subscription)> {
        if !base.settings.pubsub.enabled {
            return None;
        }
        let Some(google) = &base.google else {
            tracing::error!("PUBSUB_ENABLED is on, but carrier has no Google credentials: Pub/Sub stays off");
            return None;
        };
        let client = PubsubClient::new(base.trusted.clone(), Arc::clone(&google.tokens), &self.endpoints.pubsub);
        let subscriber = Subscriber::new(
            client.clone(),
            Events::new(base.store.repository(), base.store.repository()),
            Arc::clone(&base.workflows),
            Arc::clone(&base.runs) as _,
            deployment::subscriber(&base.settings),
        )
        .counted_by(Arc::clone(&base.usage) as _);
        let subscription = Subscription {
            subscriber: Arc::new(subscriber),
            workflows: Arc::clone(&base.workflows),
            changes: base.workflow_changes.clone(),
            takeover: Arc::clone(&self.takeover),
        };
        Some((Arc::new(client), subscription))
    }

    fn jobs(&self, base: &Base, parts: &Parts) -> Vec<Arc<dyn MaintenanceJob>> {
        let mut jobs: Vec<Arc<dyn MaintenanceJob>> = vec![
            Arc::new(BudgetedSweep {
                job: WaitChecksJob::new(Arc::clone(&parts.router)),
                max_evaluations: base.settings.github.wait_checks_max_evaluations,
            }),
            Arc::new(ReconcileJob::new(Arc::clone(&parts.router))),
            Arc::new(ReleaseClaimsJob::new(Arc::clone(&parts.router))),
            Arc::new(MergeQueueJob::new(Arc::clone(&parts.router))),
            Arc::new(PollEventsJob::new(Arc::clone(&parts.brain_events))),
        ];
        if base.settings.definition_repos.enabled {
            jobs.push(Arc::new(SyncJob(self.repos.clone())));
        }
        jobs
    }
}

fn step_types(base: &Base, parts: &Parts) -> Vec<Arc<dyn StepType>> {
    let effects = Effects::new(base.store.key_values());
    vec![
        Arc::new(GitStep::new(vec![Arc::clone(&parts.github) as _])),
        Arc::new(GitHubTrigger::new(Arc::clone(&parts.github))),
        Arc::new(GitHubStep::new(Arc::clone(&parts.github), effects.clone()).starting_runs(Arc::clone(&parts.router))),
        Arc::new(SENTRY_TRIGGER),
        Arc::new(SentryStep::new(Arc::clone(&parts.sentry), effects)),
        Arc::new(GBRAIN_TRIGGER),
        Arc::new(BrainMaintenanceStep::new(Arc::clone(&parts.server_jobs))),
        Arc::new(BrainCallStep::new(Arc::clone(&parts.server_jobs))),
        Arc::new(BrainNextItemStep),
    ]
}

/// The integrations with default workflows of their own.
fn integrations(base: &Base, parts: &Parts) -> Result<Vec<Integration>> {
    let packs = Path::new(&base.settings.app.integration_packs_path);
    let with_pack = |scopes: Arc<dyn IntegrationScopes>| {
        let pack = Pack::load(&packs.join(scopes.name()), scopes.name());
        Integration { scopes, pack, offer: None }
    };
    let github = GitHubSetups {
        github: Arc::clone(&parts.github),
        mcp: parts.mcp.clone(),
        broker_enabled: base.settings.agent_grants.broker_enabled,
    };
    let shipped = setups::pack()?;
    Ok(vec![
        Integration {
            scopes: Arc::new(GitHubScopes(Arc::clone(&parts.github))),
            offer: Some(setups::offer(&shipped, github)?),
            pack: Some(shipped),
        },
        with_pack(Arc::new(BrainScopes {
            jobs: Arc::clone(&parts.server_jobs),
            directory: Arc::clone(&base.directory),
        })),
        with_pack(Arc::new(SentryScopes(Arc::clone(&parts.sentry)))),
    ])
}

impl From<Status> for Health {
    fn from(status: Status) -> Self {
        let verdict = match status.status {
            Verdict::NotConfigured => "not_configured",
            Verdict::Unavailable => "unavailable",
            Verdict::Ok => "ok",
        };
        Self { status: verdict, detail: status.detail }
    }
}

struct BrainProbe(Arc<Brains>);

#[async_trait]
impl Probe for BrainProbe {
    async fn health(&self) -> Health {
        self.0.global().status().await.into()
    }
}

struct SentryProbe(Arc<Sentry>);

#[async_trait]
impl Probe for SentryProbe {
    async fn health(&self) -> Health {
        self.0.status().await.into()
    }
}

#[async_trait]
impl Plugin for IntegrationsPlugin {
    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let settings = &base.settings;
        let parts = self.parts(base)?;
        let clients = LlmClients {
            http: base.trusted.clone(),
            secrets: Arc::clone(&base.secrets) as _,
            google: base.google.as_ref().map(|google| Arc::clone(&google.tokens)),
        };
        let endpoints: Vec<LlmEndpoint> = settings.llm.integrations.iter().map(LlmEndpoint::from).collect();
        let llms = Arc::new(Llms::new(
            endpoints.clone(),
            &deployment::native_llm_keys(settings),
            settings.llm.default_provider.clone(),
            clients.clone(),
        ));
        let (publisher, subscription) = self.pubsub(base).unzip();
        if let Some(subscription) = &subscription {
            let _ = self.links.subscriber.set(Arc::clone(&subscription.subscriber));
        }
        let workspaces = base.google.clone().map(|google| {
            let ttl = settings.runners.workspace_url_ttl;
            Arc::new(Workspaces::new(base.trusted.clone(), google, ttl)) as Arc<dyn WorkspaceArchives>
        });
        let _ = self.base.set(base.clone());
        let _ = self.links.support.set(AgentSupport {
            llms: Some(Arc::clone(&llms) as _),
            chat: parts.chat.clone(),
            publisher: publisher.clone(),
            github: Some(Arc::clone(&parts.github)),
            brains: Some(Arc::clone(&parts.brains)),
            known_machines: Some(Arc::new(self.repos.clone())),
            upstreams: Some(Upstreams { mcp: parts.mcp.clone(), llms: endpoints, clients }),
        });
        Ok(Extensions {
            llms: Some(llms),
            mcp: Some(Arc::new(Tools::new(Arc::clone(&parts.tools))) as Arc<dyn McpTools>),
            chats: parts.chat.iter().cloned().collect(),
            publisher,
            coding: Some(Arc::new(OpenHands::new(base.trusted.clone(), deployment::open_hands(settings)))),
            workspaces,
            step_types: step_types(base, &parts),
            jobs: self.jobs(base, &parts),
            integrations: integrations(base, &parts)?,
            managed: Some(Arc::new(self.repos.clone())),
            probes: [
                ("brain", Arc::new(BrainProbe(Arc::clone(&parts.brains))) as Arc<dyn Probe>),
                ("sentry", Arc::new(SentryProbe(Arc::clone(&parts.sentry)))),
            ]
            .into(),
            background: subscription.map(|s| Arc::new(s) as Arc<dyn Background>).into_iter().collect(),
            routes: routes::all(&settings.app.api_prefix).provide(Arc::new(parts)),
            ..Extensions::default()
        })
    }

    fn connect(&self, services: &Services) -> Result<()> {
        let _ = self.takeover.set(services.takeover.clone());
        if let Some(base) = self.base.get() {
            self.repos.connect(base, services, &self.links);
        }
        Ok(())
    }
}
