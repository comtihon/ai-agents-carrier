use std::sync::{Arc, OnceLock};
use std::time::Duration;

use carrier_auth::access::{Catalog, Scoped};
use carrier_auth::directory::Directory;
use carrier_auth::identity::SenderCheck;
use carrier_auth::login::{LoginConfig, LoginScriptStore, LoginService};
use carrier_auth::policy::{AuthorizationPolicy, PolicyConfig};
use carrier_auth::service_identity::{IdentityConfig, ServiceIdentities};
use carrier_auth::settings::{AdminSettings, SectionEntry, SettingsDesk};
use carrier_auth::teams::Teams;
use carrier_auth::visibility::VisibilityRules;
use carrier_auth::Authenticator;
use carrier_config::Settings;
use carrier_core::concurrency::SlotTiming;
use carrier_core::model::{AgentDefinition, WorkflowDefinition};
use carrier_core::ports::{
    LlmProvider, MaintenanceJob, McpTools, Messaging, Publisher, Repository, RunListener, ScriptRunner, SecretSource,
    TopicPolicy,
};
use carrier_core::Result;
use carrier_datasources::model::DataSourceDefinition;
use carrier_datasources::service::{
    AgentTools, Approvals, DataSourceService, MappingModel, ServiceParts, WorkflowSources,
};
use carrier_datasources::{
    BlobStreams, ComputePolicy, CredentialPolicy, Credentials, Executor, GoogleAccess, SecretStorage, StreamSweep,
    WorkspaceAccount,
};
use carrier_net::gcp::{AccessTokens, Impersonated};
use carrier_steps::approvals::{ApprovalConfig, ApprovalDesk, ApprovalService};
use carrier_steps::artifacts::DataArtifacts;
use carrier_steps::notify::{NotifyConfig, SuspensionNotifier};
use carrier_steps::sandbox::{HostScripts, Sandbox, SandboxConfig};
use carrier_steps::scripts::{PythonRunner, ScriptDefinition, ScriptLibrary};
use carrier_steps::{ConversationCleanup, MetaLlm, StepDeps, StreamLimits, TopicPublisher};
use carrier_usage::Ledger;
use carrier_workflow::instance::{InstanceConfig, InstanceIdentity, InstanceTakeover};
use carrier_workflow::maintenance::{MaintenanceJobs, MaintenanceStep};
use carrier_workflow::outputs::{OutputLimits, StepOutputs};
use carrier_workflow::packs::{system_pack, Integration, IntegrationDeps, IntegrationWorkflows, SystemIntegration};
use carrier_workflow::trace::{TracedLlms, TracedTools};
use carrier_workflow::{
    Compiler, DeferredRuns, Definitions, RunConfig, RunDeps, RunService, Scheduler, SchedulerConfig, SchedulerDeps,
    StepRegistry,
};
use uuid::Uuid;

use super::absent::{NoLlms, NoMcp, NoTargets, NothingManaged};
use super::announced::Announced;
use super::execution::Execution;
use super::extensions::{Base, Extensions, Plugin, Process};
use super::foundation::{retention, Foundation};
use super::run_jobs::{run_jobs, RunSlot};
use super::{App, Services};
use crate::drafts::Drafts;
use crate::http::{serve_routes, Routes};
use crate::sections::{AgentSettings, ChatCheck, ChatSettings, LibraryCheck, LibrarySettings};
use crate::stars::Stars;

/// Memory for stored step outputs that were read back.
const OUTPUT_CACHE_BYTES: usize = 32 << 20;

impl App {
    /// Build every service. Nothing runs and nothing is written until
    /// [`App::start`].
    pub async fn build(foundation: Foundation, plugins: Vec<Box<dyn Plugin>>) -> Result<Self> {
        let base = base(&foundation, &plugins).await?;
        let mut extensions = Extensions::default();
        for plugin in &plugins {
            extensions = extensions.join(plugin.extend(&base).await?);
        }
        let access_control = AccessControl::new(&base, &foundation).await?;
        let app = assemble(base, foundation, access_control, extensions).await?;
        for plugin in &plugins {
            plugin.connect(&app.services)?;
            plugin.serve(&Arc::downgrade(&app.process));
        }
        Ok(app)
    }
}

/// `host:pid:nonce`.
fn instance_id(host: &str) -> String {
    format!("{host}:{}:{}", std::process::id(), &Uuid::new_v4().simple().to_string()[..8])
}

fn host() -> String {
    let named = ["HOSTNAME", "COMPUTERNAME"].into_iter().find_map(|name| std::env::var(name).ok());
    named.filter(|name| !name.is_empty()).unwrap_or_else(|| "carrier".into())
}

async fn base(foundation: &Foundation, plugins: &[Box<dyn Plugin>]) -> Result<Base> {
    let Foundation { settings, store, .. } = foundation;
    let agents: Arc<dyn Repository<AgentDefinition>> = store.repository();
    let (workflows, workflow_changes) = Announced::new(Arc::clone(&foundation.workflows));
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = Arc::new(workflows);
    let directory = Arc::new(Directory::new(store.repository(), store.repository()));
    let catalog = Catalog::new(Some(Arc::clone(&directory)))
        .with::<WorkflowDefinition>(Arc::clone(&workflows))
        .with::<AgentDefinition>(Arc::clone(&agents))
        .with::<DataSourceDefinition>(store.repository())
        .with::<ScriptDefinition>(store.repository());
    let catalog = plugins.iter().fold(catalog, |catalog, plugin| plugin.catalog(catalog, store));
    let grants = &settings.agent_grants;
    let sender = SenderCheck::new(
        grants.identity_required,
        foundation.pods.clone(),
        grants.runner_proof_max_age,
        foundation.store.key_values(),
    );
    let outputs = OutputLimits {
        inline_bytes: usize::try_from(settings.step_outputs.inline_max_bytes).unwrap_or(usize::MAX),
        resolve_bytes: settings.step_outputs.hydrate_max_bytes,
        cache_bytes: OUTPUT_CACHE_BYTES,
    };
    Ok(Base {
        settings: Arc::new(settings.clone()),
        secrets: Arc::clone(&foundation.secrets),
        store: store.clone(),
        workflows,
        workflow_changes,
        agents,
        streams: Arc::new(BlobStreams::new(Arc::clone(&foundation.blobs), retention(settings))),
        outputs: Arc::new(StepOutputs::new(Arc::clone(&foundation.blobs), outputs)),
        blobs: Arc::clone(&foundation.blobs),
        http: foundation.http.clone(),
        trusted: foundation.trusted.clone(),
        google: foundation.google.clone(),
        identities: Arc::new(identities(foundation).await?),
        directory,
        policy: Arc::new(policy(settings)),
        catalog: Arc::new(catalog),
        access: Arc::new(VisibilityRules),
        usage: Arc::new(Ledger::new(store.repository(), store.repository(), store.key_values())),
        admin_settings: AdminSettings::new(store.repository()),
        runs: DeferredRuns::new(),
        sender: Arc::new(sender),
        instance_id: instance_id(&host()),
    })
}

async fn identities(foundation: &Foundation) -> Result<ServiceIdentities> {
    let config = &foundation.settings.service_auth;
    let mut declared = Vec::new();
    for identity in config.identities() {
        let mut private_key = identity.private_key.as_ref().map(|key| key.expose().to_owned());
        if let (None, Some(name)) = (&private_key, &identity.private_key_env) {
            private_key = foundation.secrets.get(name).await?;
        }
        declared.push(IdentityConfig {
            name: identity.name,
            token_url: identity.token_url,
            client_id: identity.client_id,
            audience: identity.audience,
            scopes: identity.scopes,
            key_id: identity.key_id,
            private_key,
        });
    }
    let identities = ServiceIdentities::new(
        foundation.trusted.clone(),
        config.enabled.then_some(declared),
        config.default_identity.clone(),
        config.allowed_hosts.clone(),
    );
    if let Err(error) = identities.validate() {
        tracing::warn!("{error}");
    }
    Ok(identities)
}

/// Which roles may do what.
fn policy(settings: &Settings) -> AuthorizationPolicy {
    let config = &settings.authorization;
    AuthorizationPolicy::new(&PolicyConfig {
        enforce: config.enforce,
        project_id: config.project_id.clone(),
        access: config.access_roles.clone(),
        read: config.read_roles.clone(),
        write: config.write_roles.clone(),
        delete: config.delete_roles.clone(),
        admin: config.admin_roles.clone(),
        super_admin: config.super_admin_roles.clone(),
        chat_sessions: config.chat_session_roles.clone(),
        deny: config.deny_roles.clone(),
    })
}

/// Who may call the API.
struct AccessControl {
    policy: Arc<AuthorizationPolicy>,
    login: Arc<LoginService>,
}

impl AccessControl {
    async fn new(base: &Base, foundation: &Foundation) -> Result<Self> {
        let policy = Arc::clone(&base.policy);
        if foundation.tokens.is_none() && foundation.login_script.is_some() {
            tracing::warn!("a login script is configured but OAUTH_ENABLED is false; it never runs");
        }
        let login = LoginConfig {
            script: foundation.login_script.clone(),
            timeout: Duration::from_millis(base.settings.login_script.timeout_ms),
            worker: foundation.login_worker.clone(),
        };
        let store = LoginScriptStore::new(base.store.repository());
        let directory = Arc::clone(&base.directory);
        let login = LoginService::new(login, Some(store), Some(directory), Arc::clone(&policy)).await?;
        Ok(Self { policy, login: Arc::new(login) })
    }
}

/// The parts of data sources that steps, tools and people share.
struct Sources {
    executor: Executor,
    credentials: Arc<Credentials>,
}

fn google_access(foundation: &Foundation) -> GoogleAccess {
    let Some(google) = &foundation.google else { return GoogleAccess::default() };
    let settings = &foundation.settings.google;
    let account = |email: &String| WorkspaceAccount {
        email: email.clone(),
        tokens: Arc::new(Impersonated::new(foundation.trusted.clone(), Arc::clone(&google.tokens), email))
            as Arc<dyn AccessTokens>,
        scopes: settings.scopes.clone(),
    };
    GoogleAccess {
        own: Some(Arc::clone(&google.tokens)),
        project: foundation.settings.secrets.google_cloud_project.clone(),
        workspace: settings.impersonate_service_account.as_ref().map(account),
    }
}

fn sources(base: &Base, foundation: &Foundation, sandbox: &Arc<dyn ScriptRunner>) -> Sources {
    let Settings { datasources, sheets_compute, llm, .. } = &*base.settings;
    let policy = CredentialPolicy {
        storage: match datasources.secret_storage {
            carrier_config::settings::SecretStorage::Plaintext => SecretStorage::Plaintext,
            carrier_config::settings::SecretStorage::Protected => SecretStorage::Protected,
        },
        host_bindings: datasources.secret_host_bindings.clone(),
    };
    let vault = Arc::new(foundation.vault());
    let credentials =
        Arc::new(Credentials::new(Arc::clone(&base.identities) as _, vault, google_access(foundation), policy));
    let compute = ComputePolicy {
        enabled: sheets_compute.enabled,
        writes_enabled: sheets_compute.writes_enabled,
        max_attempts: sheets_compute.max_attempts,
        timeout: sheets_compute.timeout,
        provider: llm.meta_provider.clone(),
        model: sheets_compute.model.clone().unwrap_or_else(|| llm.meta_model.clone()),
    };
    let (http, streams) = (base.http.clone(), Arc::clone(&base.streams));
    let executor = Executor::new(http, Arc::clone(&credentials), streams, Arc::clone(sandbox), compute)
        .counted_by(Arc::clone(&base.usage) as _);
    Sources { executor, credentials }
}

fn sandbox(settings: &Settings) -> (SandboxConfig, Duration) {
    let config = &settings.script_sandbox;
    let sandbox = SandboxConfig {
        image: config.image.clone(),
        memory_mb: config.memory_mb.into(),
        namespace: config.namespace.clone().unwrap_or_else(|| settings.agents.namespace.clone()),
        workspace_limit_mb: config.workspace_limit_mb.into(),
        data_limit_mb: config.data_limit_mb.into(),
        ..SandboxConfig::default()
    };
    (sandbox, config.timeout)
}

fn approval_service(base: &Base, meta_llm: &MetaLlm, chat: Option<Arc<dyn Messaging>>) -> Arc<ApprovalService> {
    let Settings { approvals, sheets_compute, slack, .. } = &*base.settings;
    let config = ApprovalConfig {
        auto_decide_threshold: approvals.auto_decide_threshold as usize,
        generated_write_probation: sheets_compute.write_probation_runs as usize,
        veto_window: approvals.veto_window,
        wait_timeout: approvals.wait_timeout,
        poll: approvals.poll_interval,
        channel: slack.approvals_channel.clone(),
    };
    let (cases, workflows) = (base.store.repository(), Arc::clone(&base.workflows));
    Arc::new(ApprovalService::new(cases, workflows, Some(meta_llm.clone()), chat, config))
}

fn stream_limits(settings: &Settings) -> StreamLimits {
    let streams = &settings.streams;
    StreamLimits {
        read_all_max_bytes: streams.read_all_max_bytes,
        chunk_items: streams.chunk_items,
        chunk_bytes: streams.chunk_bytes,
        max_chunks: streams.max_chunks,
    }
}

/// Built the same way for the steps of every plugin.
impl Base {
    /// The same for the slots of every kind of concurrency limit.
    pub fn slot_timing(&self) -> SlotTiming {
        let agents = &self.settings.agents;
        SlotTiming::new(agents.concurrency_ttl, agents.concurrency_poll)
    }

    /// Tells people that a run waits for them. What was sent is remembered in
    /// the database, so any number of these send nothing twice.
    pub fn notifier(&self, chat: Option<Arc<dyn Messaging>>, meta_llm: MetaLlm) -> SuspensionNotifier {
        let config = NotifyConfig {
            base_url: self.settings.app.base_url.clone(),
            ui_base_url: self.settings.app.ui_base_url.clone(),
            approvals_channel: self.settings.slack.approvals_channel.clone(),
        };
        let secrets: Arc<dyn SecretSource> = Arc::clone(&self.secrets) as _;
        SuspensionNotifier::new(self.http.clone(), chat, secrets, self.store.key_values(), Some(meta_llm), config)
    }

    /// Publishes to the topics the deployment allows.
    pub fn topics(&self, publisher: Option<Arc<dyn Publisher>>) -> TopicPublisher {
        let policy = TopicPolicy {
            project_id: self.settings.pubsub.project_id.clone(),
            allowed_topics: self.settings.pubsub.publish_allowed_topics.clone(),
        };
        TopicPublisher::new(publisher, policy)
    }
}

async fn assemble(base: Base, foundation: Foundation, access: AccessControl, extensions: Extensions) -> Result<App> {
    let settings = Arc::clone(&base.settings);
    let store = &base.store;
    let llms = extensions.llms.clone().unwrap_or_else(|| Arc::new(NoLlms));
    let llms: Arc<dyn LlmProvider> = Arc::new(TracedLlms::new(llms));
    let mcp = extensions.mcp.clone().unwrap_or_else(|| Arc::new(NoMcp));
    let mcp: Arc<dyn McpTools> = Arc::new(TracedTools::new(mcp));
    let chat = extensions.chats.first().cloned();
    let meta_llm =
        MetaLlm::new(Arc::clone(&llms), settings.llm.meta_provider.clone(), Some(settings.llm.meta_model.clone()));

    let (sandbox_config, sandbox_timeout) = sandbox(&settings);
    let host_scripts: Arc<dyn ScriptRunner> = Arc::new(HostScripts::new(&sandbox_config.python));
    let sandbox: Arc<dyn ScriptRunner> = Arc::new(Sandbox::new(sandbox_config));
    let Sources { executor, credentials } = sources(&base, &foundation, &sandbox);
    let library = ScriptLibrary::new(store.repository());
    let approvals = approval_service(&base, &meta_llm, chat.clone());
    let artifacts = Arc::new(DataArtifacts::new(store.repository(), Arc::clone(&base.streams), retention(&settings)));
    let notifier = base.notifier(chat, meta_llm);
    let workflow_sources = WorkflowSources::new(store.repository(), Arc::clone(&base.catalog), executor.clone());
    let python = PythonRunner::new(
        library.clone(),
        sandbox,
        host_scripts,
        Arc::clone(&base.streams),
        extensions.workspaces.clone(),
        sandbox_timeout,
    )
    .counted_by(Arc::clone(&base.usage) as _);

    // Step types, then the jobs one of them runs.
    let mut registry = StepRegistry::new();
    let built_in = carrier_steps::register(&StepDeps {
        http: base.http.clone(),
        identity: Some(Arc::clone(&base.identities) as _),
        llms: Arc::clone(&llms),
        mcp: Arc::clone(&mcp),
        chats: extensions.chats.clone(),
        publisher: base.topics(extensions.publisher.clone()),
        coding: extensions.coding.clone(),
        runs: Arc::clone(&base.runs) as _,
        workflow_storage: store.workflow_storage(),
        key_values: store.key_values(),
        sources: Arc::new(workflow_sources),
        streams: Arc::clone(&base.streams),
        stream_limits: stream_limits(&settings),
        artifacts: Some(Arc::clone(&artifacts)),
        python,
        approvals: settings.approvals.enabled.then(|| Arc::clone(&approvals)),
        notifier: Arc::new(notifier),
    });
    for step_type in built_in.into_iter().chain(extensions.step_types) {
        registry.register(step_type)?;
    }
    let desk = Arc::new(ApprovalDesk::new(Arc::clone(&approvals), Arc::clone(&base.runs) as _));
    let run_slot: RunSlot = Arc::new(OnceLock::new());
    let mut jobs = MaintenanceJobs::new();
    let sweep = StreamSweep::new(Arc::clone(&base.blobs), retention(&settings));
    let own: [Arc<dyn MaintenanceJob>; 2] = [Arc::clone(&desk) as _, Arc::new(sweep)];
    for job in own.into_iter().chain(run_jobs(&run_slot)).chain(extensions.jobs) {
        jobs.register(job)?;
    }
    let system = Integration {
        scopes: Arc::new(SystemIntegration),
        pack: Some(system_pack(&jobs, &intervals(&settings))?),
        offer: None,
    };
    let maintenance_jobs = jobs.list().map(|(name, _)| name).collect();
    registry.register(Arc::new(MaintenanceStep::new(Arc::new(jobs))))?;
    let registry = Arc::new(registry);

    // Runs.
    let stored_outputs = settings.step_outputs.offload.then(|| Arc::clone(&base.outputs));
    let compiler = Compiler::new(Arc::clone(&registry), stored_outputs.clone());
    let mut listeners: Vec<Arc<dyn RunListener>> = vec![Arc::clone(&artifacts) as _, Arc::clone(&approvals) as _];
    listeners
        .extend(extensions.coding.map(|coding| Arc::new(ConversationCleanup::new(coding)) as Arc<dyn RunListener>));
    listeners.extend(extensions.listeners);
    let ownership = &settings.run_ownership;
    let runs = Arc::new(RunService::new(
        RunDeps {
            runs: store.runs(),
            workflows: Arc::clone(&base.workflows),
            checkpoints: store.checkpointer(),
            values: store.key_values(),
            leases: store.leases(),
            compiler: compiler.clone(),
            outputs: stored_outputs,
            access: Arc::clone(&base.access),
            runtimes: extensions.runtimes,
            listeners,
        },
        RunConfig {
            lease_ttl: ownership.lease_ttl,
            heartbeat: ownership.heartbeat,
            takeover_interval: ownership.takeover_interval,
            max_recoveries: ownership.recovery_max_attempts,
            slots: base.slot_timing(),
            ..RunConfig::new(&base.instance_id)
        },
    ));
    base.runs.connect(&runs);
    let _ = run_slot.set(Arc::downgrade(&runs));
    let scheduler = Arc::new(Scheduler::new(
        SchedulerDeps {
            workflows: Arc::clone(&base.workflows),
            runs: store.runs(),
            leases: store.leases(),
            values: store.key_values(),
            starter: Arc::clone(&base.runs) as _,
        },
        SchedulerConfig {
            poll: settings.schedules.poll,
            misfire_grace: settings.schedules.misfire_grace,
            claim_ttl: settings.schedules.claim_ttl,
            instance_id: base.instance_id.clone(),
        },
    ));

    // What people and tools use.
    let mut integrations = vec![system];
    integrations.extend(extensions.integrations);
    let integrations = IntegrationWorkflows::new(
        IntegrationDeps {
            registry,
            workflows: Arc::clone(&base.workflows),
            agents: Arc::clone(&base.agents),
            values: store.key_values(),
            access: Arc::clone(&base.access),
        },
        integrations,
    );
    let tool_approvals = settings.approvals.enabled.then(|| Arc::clone(&approvals) as Arc<dyn Approvals>);
    let sources = DataSourceService::new(ServiceParts {
        stored: store.repository(),
        catalog: Arc::clone(&base.catalog),
        directory: Some(Arc::clone(&base.directory)),
        executor: executor.clone(),
        client: base.http.clone(),
        credentials,
        llms: Arc::clone(&llms),
        mapping_model: MappingModel {
            provider: settings.llm.meta_provider.clone(),
            model: Some(settings.llm.meta_model.clone()),
        },
        approvals: tool_approvals.clone(),
        shelf: Some(Arc::new(library.clone())),
        // Tools are listed from the stored definitions on every request.
        listener: None,
    });
    let management_key = settings.mcp.management_api_key.as_ref().map(|key| key.expose());
    let authenticator = Authenticator::new(
        foundation.tokens,
        access.policy,
        Some(Arc::clone(&base.directory)),
        Some(Arc::clone(&access.login)),
        management_key,
    );
    let execution = Arc::new(Execution::new(Arc::clone(&scheduler), Arc::clone(&runs), extensions.closing));
    let takeover = settings.instance_takeover_active().then(|| takeover(&base, &execution));

    let services = Arc::new(Services {
        authenticator,
        sender: base.sender,
        identities: base.identities,
        teams: Teams::new(Arc::clone(&base.directory), Arc::clone(&base.catalog)),
        directory: base.directory,
        login: access.login,
        admin_settings: base.admin_settings,
        stars: Stars::new(store.repository()),
        drafts: Drafts::new(store.repository()),
        settings_desk: SettingsDesk::new(
            store.repository(),
            sections(&llms, store, &base.agents).into_iter().chain(extensions.sections),
        )?,
        workflows: Scoped::new(Arc::clone(&base.workflows), Arc::clone(&base.catalog)),
        stored_workflows: base.workflows,
        agents: Scoped::new(base.agents, Arc::clone(&base.catalog)),
        scripts: Scoped::new(store.repository(), Arc::clone(&base.catalog)),
        catalog: base.catalog,
        usage: base.usage,
        targets: extensions.targets.unwrap_or_else(|| Arc::new(NoTargets)),
        managed: extensions.managed.unwrap_or_else(|| Arc::new(NothingManaged)),
        definitions: Definitions::new(compiler, Some(Arc::new(library))),
        integrations,
        runs,
        run_store: store.runs(),
        outputs: base.outputs,
        blobs: base.blobs,
        artifacts,
        approvals,
        desk,
        sources,
        source_tools: AgentTools::new(store.repository(), executor, tool_approvals, store.runs()),
        datasources_key_unusable: foundation.datasources_key_unusable,
        scheduler,
        maintenance_jobs,
        llms,
        mcp,
        chats: extensions.chats,
        probes: extensions.probes,
        takeover,
        store: store.clone(),
        secrets: base.secrets,
        settings: foundation.settings,
    });
    let routes =
        Routes::default().merge(crate::routes::all(&services.settings.app.api_prefix)).merge(extensions.routes);
    let (router, inside, routes) = serve_routes(routes, Arc::clone(&services))?;
    let process = Arc::new(Process { services: Arc::clone(&services), inside });
    let Extensions { background, upgrades, .. } = extensions;
    Ok(App { services, process, router, routes, execution, background, upgrades })
}

/// The settings of what is built in.
fn sections(
    llms: &Arc<dyn LlmProvider>,
    store: &carrier_store::Store,
    agents: &Arc<dyn Repository<AgentDefinition>>,
) -> Vec<SectionEntry> {
    let library = SectionEntry::of::<LibrarySettings>().checked(Arc::new(LibraryCheck(Arc::clone(llms))));
    let chat = SectionEntry::of::<ChatSettings>().checked(Arc::new(ChatCheck {
        llms: Arc::clone(llms),
        agents: Arc::clone(agents),
        runners: store.repository(),
        pools: store.repository(),
    }));
    vec![SectionEntry::of::<AgentSettings>(), library, chat]
}

/// What the deployment sets for housekeeping people can change afterwards.
fn intervals(settings: &Settings) -> [(&'static str, Duration); 3] {
    let at_least = |interval: Duration, least| {
        if interval.is_zero() {
            interval
        } else {
            interval.max(Duration::from_secs(least))
        }
    };
    [
        ("quota.queue", at_least(settings.quota.queue_tick, 5)),
        ("runners.proxy_release", at_least(settings.runners.proxy_release_check_interval, 60)),
        ("github.wait_checks", at_least(settings.github.wait_checks_interval, 60)),
    ]
}

fn takeover(base: &Base, execution: &Arc<Execution>) -> Arc<InstanceTakeover> {
    let settings = &base.settings.instance_takeover;
    let identity = InstanceIdentity {
        instance_id: base.instance_id.clone(),
        revision: settings.cloud_run_revision.clone().unwrap_or_default(),
        host: host(),
    };
    let config = InstanceConfig {
        service: settings.document_key().to_owned(),
        claim_delay: settings.claim_delay,
        poll: settings.poll,
        heartbeat: settings.heartbeat,
        handover_timeout: settings.handover_timeout,
        churn_max_claims: settings.churn_max_claims as usize,
        churn_window: settings.churn_window,
    };
    let takeover = InstanceTakeover::new(base.store.key_values(), identity, config, Arc::clone(execution) as _);
    if !settings.traffic_gate {
        takeover.saw_traffic();
    }
    Arc::new(takeover)
}
