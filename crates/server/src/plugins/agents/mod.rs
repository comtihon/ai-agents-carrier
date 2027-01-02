//! Agents: where they run, what they get, what machines and people do with
//! them. Everything is built here from the settings, once, and shared by the
//! step types, the jobs and the routes.

mod background;
mod broker;
mod ports;
mod registry;
pub(super) mod routes;
mod targets;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::acp::granted::MachineAccess;
use carrier_agents::callbacks::AgentCallbacks;
use carrier_agents::cleanup::AgentCleanup;
use carrier_agents::concurrency::{CopiedLimits, SeparateLimits, Slots};
use carrier_agents::default_agent::OwnerRuntimes;
use carrier_agents::inbox::Inbox;
use carrier_agents::limits::LimitPolicy;
use carrier_agents::model::{AgentTaskRecord, Runner, RuntimePool};
use carrier_agents::outcome::Judge;
use carrier_agents::pools::{PoolStores, RuntimePools};
use carrier_agents::quota::{QuotaQueue, QuotaRelease};
use carrier_agents::runners::{
    Enrollments, Machines, ProxyUpdates, ReleasePolicy, ReleaseWatch, RunnerHub, RunnerSockets, RunnerWorkspaces,
};
use carrier_agents::runtimes::{
    AgentHttp, AgentServers, AgentVolumes, Desk, DockerHost, HelmPolicy, HostedRuntime, K8sConfig, K8sHost, LocalHost,
    Polling, PoolRuntime, PoolTimes, RegistryLogin, RunnerRuntime, Runtimes,
};
use carrier_agents::step::{AgentExecutor, AgentStep, Provisions, QueuedExecutor};
use carrier_auth::access::{Catalog, Scoped};
use carrier_auth::grants::GrantAuthority;
use carrier_auth::identity::ProofVerifier;
use carrier_config::settings::ProxyChannel;
use carrier_config::Settings;
use carrier_core::ports::{
    AccessPolicy, AgentRuntime, LlmProvider, MaintenanceJob, Notifier, Repository, RunListener, RunResumer, RunStore,
    WorkspaceArchives,
};
use carrier_core::Result;
use carrier_steps::MetaLlm;
use carrier_store::blob::{GcsUrlSigner, GcsWorkspaces};
use carrier_store::Store;
use carrier_workflow::trace::TracedLlms;

use self::background::Presence;
use self::broker::Broker;
use self::ports::{AppTokens, DeploymentGrants, Memory, ProvenKeys, Rules};
use self::targets::Targets;
use super::chat_sessions::SessionDirectories;
use super::{AgentParts, AgentSupport, Links};
use crate::app::{Base, Extensions, NoLlms, Plugin, Upgrade};

/// See the module documentation.
pub struct AgentsPlugin {
    links: Arc<Links>,
    storage: String,
}

impl AgentsPlugin {
    pub fn new(links: Arc<Links>) -> Self {
        Self { links, storage: "https://storage.googleapis.com".into() }
    }

    /// Look for the files of agents at another endpoint than Google's.
    pub fn with_storage(self, endpoint: &str) -> Self {
        Self { storage: endpoint.trim_end_matches('/').to_owned(), ..self }
    }
}

/// Connected machines, for the routes that serve them.
struct Runners {
    machines: Arc<Machines>,
    enrollments: Enrollments,
    sockets: RunnerSockets,
    watch: Arc<ReleaseWatch>,
    stored: Arc<dyn Repository<Runner>>,
}

/// What the routes of this plugin work with.
struct AgentApi {
    /// `None`: `ACP_RUNNERS_ENABLED` is off.
    runners: Option<Runners>,
    pools: Arc<RuntimePools>,
    scoped_pools: Scoped<RuntimePool>,
    slots: Slots,
    copied: CopiedLimits,
    queue: QuotaQueue,
    release: Arc<QuotaRelease>,
    callbacks: AgentCallbacks,
    /// Who sees which run, for the view of the slots.
    access: Arc<dyn AccessPolicy>,
    broker: Option<Broker>,
    /// Signs downloads of files agents left in a bucket.
    signer: Option<GcsUrlSigner>,
    /// Where those buckets are.
    storage: String,
    google: Option<crate::app::Google>,
    trusted: carrier_net::HttpClient,
}

struct RuntimeLimits(SeparateLimits);

#[async_trait]
impl Upgrade for RuntimeLimits {
    async fn upgrade(&self) -> Result<()> {
        self.0.run().await
    }
}

async fn signer(base: &Base) -> Option<GcsUrlSigner> {
    let google = base.google.as_ref()?;
    match GcsUrlSigner::discover(base.trusted.clone(), Arc::clone(&google.tokens), &google.adc).await {
        Ok(signer) => signer,
        Err(error) => {
            // Agents that keep no workspace do not need it.
            tracing::warn!(%error, "carrier cannot sign URLs of agent workspaces");
            None
        }
    }
}

fn desk(
    base: &Base,
    support: &AgentSupport,
    slots: &Slots,
    archives: Arc<dyn WorkspaceArchives>,
    authority: &Arc<GrantAuthority>,
) -> Desk {
    let Settings { llm, quota, agent_grants, .. } = &*base.settings;
    Desk {
        runs: base.store.runs(),
        tasks: base.store.repository::<AgentTaskRecord>(),
        slots: slots.clone(),
        grants: Arc::new(DeploymentGrants::new(&base.settings, Arc::clone(authority))),
        archives,
        publisher: base.topics(support.publisher.clone()),
        inbox: Inbox::default(),
        limits: LimitPolicy {
            default_tz: quota.default_time_zone.clone(),
            margin_s: quota.resume_margin.as_secs(),
            retry_s: quota.retry.as_secs(),
        },
        machine_access: MachineAccess::new(agent_grants.machine_access.iter().cloned()),
        judge: Judge { llm: llms(support), provider: llm.meta_provider.clone(), model: Some(llm.meta_model.clone()) },
        values: base.store.key_values(),
        usage: Arc::clone(&base.usage) as _,
    }
}

/// The models carrier itself asks about agents, with the calls in the trace of
/// their run.
pub(super) fn llms(support: &AgentSupport) -> Arc<dyn LlmProvider> {
    Arc::new(TracedLlms::new(support.llms.clone().unwrap_or_else(|| Arc::new(NoLlms))))
}

fn k8s(base: &Base, http: &AgentHttp) -> K8sHost {
    let Settings { agents, agent_grants, .. } = &*base.settings;
    // Where the identity is demanded, pods must get the token that proves it.
    let proves = agent_grants.identity_pod_tokens || agent_grants.identity_required;
    let config = K8sConfig {
        namespace: agents.namespace.clone(),
        callback_url: base.settings.agent_facing_url().to_owned(),
        service_account: agents.service_account.clone(),
        identity_audience: proves.then(|| agent_grants.identity_audience.clone()),
        policy: HelmPolicy {
            charts: agents.helm_chart_allowlist.clone(),
            registry_logins: agents.helm_registry_login_allowlist.clone(),
        },
    };
    let tokens = base.google.as_ref().map(|google| Arc::clone(&google.tokens));
    let store = &base.store;
    K8sHost::new(config, http.clone(), tokens, store.repository(), store.repository(), store.runs())
}

/// The runtimes whose servers carrier starts itself.
fn hosted(base: &Base, desk: &Desk, k8s: &Arc<K8sHost>, http: &AgentHttp) -> Vec<Arc<HostedRuntime>> {
    let agents = &base.settings.agents;
    let url = base.settings.agent_facing_url();
    let polling = || Polling { interval: agents.poll_interval, max_loops: agents.max_loops };
    let local = LocalHost::new(agents.local_dir.clone().map(Into::into), &agents.local_command, url, http.clone());
    let mut runtimes = vec![
        Arc::new(HostedRuntime::new(desk.clone(), Arc::new(local), http.clone(), polling())),
        Arc::new(HostedRuntime::new(desk.clone(), Arc::clone(k8s) as _, http.clone(), polling())),
    ];
    let login = agents.docker_registry_username.clone().zip(agents.docker_registry_password.as_ref());
    let login = login.map(|(username, password)| RegistryLogin { username, password: password.expose().to_owned() });
    match DockerHost::new(http.clone(), login, url) {
        Ok(docker) => {
            runtimes.push(Arc::new(HostedRuntime::new(desk.clone(), Arc::new(docker), http.clone(), polling())));
        }
        Err(error) => tracing::info!(%error, "agents cannot run in Docker here"),
    }
    runtimes
}

/// Where agents run on machines people connected.
struct Fleet {
    hub: Arc<RunnerHub>,
    updates: Arc<ProxyUpdates>,
    runners: Arc<dyn Repository<Runner>>,
    pools: Arc<RuntimePools>,
}

impl Fleet {
    fn new(base: &Base) -> Self {
        let store = &base.store;
        let runners: Arc<dyn Repository<Runner>> = store.repository();
        let hub = Arc::new(RunnerHub::new(&base.instance_id, Arc::clone(&runners), store.leases()));
        let repo = &base.settings.runners.proxy_repo;
        let updates = Arc::new(ProxyUpdates::new(Arc::clone(&hub), store.repository(), base.http.clone(), repo));
        let stores = PoolStores {
            pools: store.repository(),
            assignments: store.repository(),
            agents: Arc::clone(&base.agents),
            runners: Arc::clone(&runners),
            runs: store.runs(),
        };
        let pools = Arc::new(RuntimePools::new(stores, Arc::clone(&hub), Arc::new(Rules)));
        Self { hub, updates, runners, pools }
    }

    fn runtimes(&self, base: &Base, desk: &Desk) -> [Arc<dyn AgentRuntime>; 2] {
        let config = &base.settings.runners;
        let url = base.settings.runner_facing_url();
        let (hub, runners) = (Arc::clone(&self.hub), Arc::clone(&self.runners));
        let runner = Arc::new(RunnerRuntime::new(desk.clone(), hub, runners, url, config.wait));
        let times = PoolTimes { grace: config.pool_grace, wait: Some(config.pool_wait).filter(|wait| !wait.is_zero()) };
        let pool = PoolRuntime::new(desk.clone(), Arc::clone(&self.pools), Arc::clone(&runner), times);
        [runner, Arc::new(pool)]
    }

    /// `None` when machines cannot be connected.
    fn api(&self, base: &Base, support: &AgentSupport) -> Option<Runners> {
        let config = &base.settings.runners;
        if !config.enabled {
            return None;
        }
        let proofs = ProofVerifier::new(base.settings.agent_grants.runner_proof_max_age, base.store.key_values());
        let policy = ReleasePolicy {
            enabled: config.proxy_auto_update,
            staging: config.proxy_release_channel == ProxyChannel::Staging,
            soak: config.proxy_release_soak,
            require_bot: config.proxy_release_require_bot,
            bot_logins: config.proxy_release_bot_logins.clone(),
        };
        let (hub, updates) = (|| Arc::clone(&self.hub), || Arc::clone(&self.updates));
        let agents = Arc::clone(&base.agents);
        let chats = Arc::new(SessionDirectories(base.store.repository()));
        let workspaces = RunnerWorkspaces::new(hub(), base.store.runs()).with(chats);
        Some(Runners {
            machines: Arc::new(Machines::new(hub(), updates(), agents, Arc::new(Rules), config.enroll_roles.clone())),
            enrollments: Enrollments::new(
                base.store.repository(),
                Arc::clone(&self.runners),
                Arc::new(ProvenKeys(proofs)),
                support.known_machines.clone(),
                config.enrollment_ttl,
            ),
            sockets: RunnerSockets::new(hub(), updates(), workspaces),
            watch: Arc::new(ReleaseWatch::new(updates(), policy)),
            stored: Arc::clone(&self.runners),
        })
    }
}

#[async_trait]
impl Plugin for AgentsPlugin {
    fn catalog(&self, catalog: Catalog, store: &Store) -> Catalog {
        catalog.with(store.repository::<Runner>()).with(store.repository::<RuntimePool>())
    }

    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let support = self.links.support.get().cloned().unwrap_or_default();
        let (settings, store) = (&base.settings, &base.store);
        let runs: Arc<dyn RunStore> = store.runs();
        let resumer: Arc<dyn RunResumer> = Arc::clone(&base.runs) as _;

        let fleet = Fleet::new(base);
        let slots = Slots::new(store.leases(), Arc::clone(&base.agents), Arc::clone(&fleet.runners));
        let slots = slots.with_timing(base.slot_timing());
        let signer = signer(base).await.map(|signer| signer.with_endpoint(&self.storage));
        let archives: Arc<dyn WorkspaceArchives> =
            Arc::new(GcsWorkspaces::new(signer.clone(), settings.runners.workspace_url_ttl));
        // One for minting, revoking and checking: a revocation that cannot be
        // stored is known only to the authority that made it.
        let authority = Arc::new(ports::authority(base));
        let desk = desk(base, &support, &slots, Arc::clone(&archives), &authority);

        // Agents have addresses inside the cluster or on this machine.
        let http = AgentHttp::new(base.trusted.clone());
        let k8s = Arc::new(k8s(base, &http));
        let hosted = hosted(base, &desk, &k8s, &http);
        let mut runtimes: Vec<_> = hosted.iter().map(|runtime| Arc::clone(runtime) as Arc<dyn AgentRuntime>).collect();
        runtimes.extend(fleet.runtimes(base, &desk));

        let github = Arc::new(AppTokens(support.github.clone()));
        let queue = QuotaQueue::new(store.repository(), Arc::clone(&fleet.pools) as _);
        let executor = QueuedExecutor {
            agents: AgentExecutor {
                desk: desk.clone(),
                agents: Arc::clone(&base.agents),
                runners: Arc::clone(&fleet.runners),
                hub: Arc::clone(&fleet.hub),
                runtimes: Runtimes::new(runtimes.clone()),
                provisions: Provisions {
                    registry: Arc::new(registry::registry(settings, &base.secrets)?),
                    secrets: Arc::clone(&base.secrets) as _,
                    github: Arc::clone(&github) as _,
                    git: Arc::clone(&github) as _,
                    memory: Arc::new(Memory(support.brains.clone())),
                },
            },
            queue: queue.clone(),
        };
        let meta = &settings.llm;
        let meta_llm = MetaLlm::new(llms(&support), meta.meta_provider.clone(), Some(meta.meta_model.clone()));
        let notifier: Arc<dyn Notifier> = Arc::new(base.notifier(support.chat.clone(), meta_llm));
        let cleanup: Arc<dyn RunListener> = Arc::new(AgentCleanup {
            desk,
            workspaces: RunnerWorkspaces::new(Arc::clone(&fleet.hub), Arc::clone(&runs)),
        });
        let release = Arc::new(QuotaRelease::new(queue.clone(), Arc::clone(&resumer)));
        let runners = fleet.api(base, &support);

        let mut jobs: Vec<Arc<dyn MaintenanceJob>> = vec![
            Arc::clone(&release) as _,
            Arc::new(AgentServers { runtimes: hosted, k8s: Arc::clone(&k8s) }),
            Arc::new(AgentVolumes(k8s)),
        ];
        jobs.extend(runners.iter().filter(|r| r.watch.policy.enabled).map(|r| Arc::clone(&r.watch) as _));

        let targets = Targets {
            machines: runners.as_ref().map(|r| Arc::clone(&r.machines)),
            pools: Arc::clone(&fleet.pools),
            stored_pools: store.repository(),
            github,
        };
        let parts = AgentParts {
            executor: executor.clone(),
            owners: OwnerRuntimes {
                runners: Arc::clone(&fleet.runners),
                hub: Arc::clone(&fleet.hub),
                pools: Arc::clone(&fleet.pools),
            },
            hub: Arc::clone(&fleet.hub),
            notifier: Arc::clone(&notifier),
            cleanup: Arc::clone(&cleanup),
        };
        if self.links.agents.set(parts).is_err() {
            return Err(carrier_core::Error::internal("the agents plugin was extended twice"));
        }
        let api = AgentApi {
            storage: self.storage.clone(),
            scoped_pools: Scoped::new(store.repository(), Arc::clone(&base.catalog)),
            pools: fleet.pools,
            slots,
            copied: CopiedLimits(store.key_values()),
            queue,
            release,
            callbacks: AgentCallbacks { runs, tasks: store.repository(), resumer, notifier: Arc::clone(&notifier) },
            access: Arc::clone(&base.access),
            broker: Broker::new(base, &authority, support.upstreams.as_ref()),
            signer,
            google: base.google.clone(),
            trusted: base.trusted.clone(),
            runners,
        };
        let separate =
            SeparateLimits { agents: Arc::clone(&base.agents), runners: fleet.runners, values: store.key_values() };
        Ok(Extensions {
            upgrades: vec![Arc::new(RuntimeLimits(separate))],
            step_types: vec![Arc::new(AgentStep::new(executor, notifier))],
            workspaces: Some(archives),
            runtimes,
            listeners: vec![cleanup],
            jobs,
            targets: Some(Arc::new(targets)),
            routes: routes::all(&Arc::new(api), &settings.app.api_prefix),
            background: vec![Arc::new(Presence { agents: Arc::clone(&base.agents), hub: fleet.hub })],
            ..Extensions::default()
        })
    }
}
