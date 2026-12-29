use std::sync::Arc;
use std::time::Duration;

use carrier_core::concurrency::SlotTiming;
use carrier_core::model::{Caller, Run, WorkflowDefinition};
use carrier_core::ports::{AccessPolicy, DataStreams, KeyValueStore, RunStore, StartRun, StreamRetention};
use carrier_core::step::StepType;
use carrier_core::{json, Value};
use carrier_datasources::BlobStreams;
use carrier_graph::Checkpointer;
use carrier_net::{HttpClient, HttpOptions};
use carrier_steps::approvals::{ApprovalConfig, ApprovalDesk, ApprovalService};
use carrier_steps::artifacts::DataArtifacts;
use carrier_steps::notify::{NotifyConfig, SuspensionNotifier};
use carrier_steps::scripts::{PythonRunner, ScriptLibrary};
use carrier_steps::{StepDeps, StreamLimits, TopicPublisher};
use carrier_store::memory::MemoryBlobStore;
use carrier_store::Store;
use carrier_workflow::outputs::{OutputLimits, StepOutputs};
use carrier_workflow::{Compiler, DeferredRuns, Definitions, RunConfig, RunDeps, RunService, StepRegistry};

use crate::database::Database;
use crate::outside::{Outside, Window};

struct Everybody;

impl AccessPolicy for Everybody {
    fn can_see(&self, _: &Caller, _: &WorkflowDefinition) -> bool {
        true
    }

    fn can_manage_integration(&self, _: &Caller, _: &str) -> bool {
        true
    }
}

/// What a restart does not touch.
#[derive(Clone)]
pub struct Ground {
    pub database: Database,
    pub blobs: MemoryBlobStore,
    pub outside: Arc<Outside>,
}

impl Ground {
    pub fn new(database: Database) -> Self {
        Self { database, blobs: MemoryBlobStore::default(), outside: Arc::default() }
    }
}

/// The storage a run service works with.
pub struct Ports {
    pub runs: Arc<dyn RunStore>,
    pub checkpoints: Arc<dyn Checkpointer>,
    pub values: Arc<dyn KeyValueStore>,
}

/// How a process differs from a healthy one with the built-in steps.
pub struct Process {
    pub types: Vec<Arc<dyn StepType>>,
    pub config: RunConfig,
    /// How long a run may be without an owner before it counts as abandoned.
    pub unowned_grace: Duration,
    /// Puts something between the process and its storage.
    pub storage: Box<dyn FnOnce(Ports) -> Ports + Send>,
}

impl Process {
    pub fn new(name: &str) -> Self {
        let slots = SlotTiming { poll: Duration::from_millis(5), ..SlotTiming::default() };
        let config = RunConfig { heartbeat: Duration::from_millis(20), slots, ..RunConfig::new(name) };
        Self { types: Vec::new(), config, unowned_grace: Duration::from_secs(60), storage: Box::new(|ports| ports) }
    }
}

/// One carrier process.
pub struct World {
    pub ground: Ground,
    pub store: Store,
    pub definitions: Definitions,
    pub runs: RunService,
    pub artifacts: Arc<DataArtifacts>,
    pub approvals: Arc<ApprovalService>,
    pub desk: ApprovalDesk,
}

impl World {
    pub async fn new(database: Database) -> Self {
        Self::on(Ground::new(database), "first").await
    }

    /// Start a process called `name`.
    pub async fn on(ground: Ground, name: &str) -> Self {
        Self::start_process(ground, Process::new(name)).await
    }

    pub async fn with_types(ground: Ground, name: &str, types: Vec<Arc<dyn StepType>>) -> Self {
        Self::start_process(ground, Process { types, ..Process::new(name) }).await
    }

    pub async fn start_process(ground: Ground, process: Process) -> Self {
        let Process { types: more, config, unowned_grace, storage } = process;
        let store = ground.database.open().await.with_unowned_grace(unowned_grace);
        let ports = Ports { runs: store.runs(), checkpoints: store.checkpointer(), values: store.key_values() };
        let Ports { runs: run_store, checkpoints, values: key_values } = storage(ports);
        let blobs = Arc::new(ground.blobs.clone());
        let streams: Arc<dyn DataStreams> = Arc::new(BlobStreams::new(blobs.clone(), StreamRetention::default()));
        let window = Arc::new(Window(Arc::clone(&ground.outside), Arc::clone(&streams)));
        let http = HttpClient::trusted(HttpOptions::default()).unwrap();
        let library = ScriptLibrary::new(store.repository());
        let limit = Duration::from_secs(60);
        let python =
            PythonRunner::new(library.clone(), window.clone(), window.clone(), Arc::clone(&streams), None, limit);
        let artifacts =
            Arc::new(DataArtifacts::new(store.repository(), Arc::clone(&streams), StreamRetention::default()));
        let approval = ApprovalConfig::default();
        let approvals = Arc::new(ApprovalService::new(store.repository(), store.repository(), None, None, approval));
        let notify = NotifyConfig { base_url: "https://carrier.example".into(), ..NotifyConfig::default() };
        let notifier =
            SuspensionNotifier::new(http.clone(), None, window.clone(), Arc::clone(&key_values), None, notify);
        let runs = DeferredRuns::new();
        let deps = StepDeps {
            http,
            identity: None,
            llms: window.clone(),
            mcp: window.clone(),
            chats: vec![window.clone()],
            publisher: TopicPublisher::new(None, Default::default()),
            coding: None,
            runs: runs.clone(),
            workflow_storage: store.workflow_storage(),
            key_values: Arc::clone(&key_values),
            sources: window,
            streams,
            stream_limits: StreamLimits::default(),
            artifacts: Some(Arc::clone(&artifacts)),
            python,
            approvals: Some(Arc::clone(&approvals)),
            notifier: Arc::new(notifier),
        };
        let mut registry = StepRegistry::new();
        for step_type in carrier_steps::register(&deps).into_iter().chain(more) {
            registry.register(step_type).unwrap();
        }
        let outputs = Arc::new(StepOutputs::new(blobs, OutputLimits::default()));
        let compiler = Compiler::new(Arc::new(registry), Some(Arc::clone(&outputs)));
        let deps = RunDeps {
            runs: run_store,
            workflows: store.repository(),
            checkpoints,
            values: key_values,
            leases: store.leases(),
            compiler: compiler.clone(),
            outputs: Some(outputs),
            access: Arc::new(Everybody),
            runtimes: Vec::new(),
            listeners: vec![artifacts.clone(), approvals.clone()],
        };
        let service = RunService::new(deps, config);
        runs.connect(&service);
        let desk = ApprovalDesk::new(Arc::clone(&approvals), runs);
        let definitions = Definitions::new(compiler, Some(Arc::new(library)));
        Self { ground, store, definitions, runs: service, artifacts, approvals, desk }
    }

    pub fn outside(&self) -> &Outside {
        &self.ground.outside
    }

    /// Check a definition as a save through the API does, and store it.
    pub async fn save(&self, definition: Value) -> WorkflowDefinition {
        let mut workflow: WorkflowDefinition = serde_json::from_value(definition).unwrap();
        self.definitions.prepare(&Caller::System, &mut workflow).await.unwrap();
        self.store.repository().put(&workflow).await.unwrap();
        workflow
    }

    /// Save `definition` as workflow `wf` and start it; the run's id.
    pub async fn begin(&self, mut definition: Value, state: Value) -> String {
        definition["id"] = "wf".into();
        self.save(definition).await;
        self.start("wf", state).await
    }

    pub async fn start(&self, workflow: &str, state: Value) -> String {
        let state = state.as_object().cloned().unwrap();
        let request =
            StartRun { workflow_id: workflow.into(), user_request: "go".into(), state, ..StartRun::default() };
        self.runs.start_as(&Caller::System, request).await.unwrap().id
    }

    /// The run once nothing executes any more.
    pub async fn settled(&self, id: &str) -> Run {
        self.runs.idle().await;
        self.get(id).await
    }

    pub async fn get(&self, id: &str) -> Run {
        self.store.runs().get(id).await.unwrap().unwrap()
    }

    /// Run `steps` with an empty state until the run ends or pauses.
    pub async fn run(&self, steps: Value) -> Run {
        let id = self.begin(json!({ "steps": steps }), json!({})).await;
        self.settled(&id).await
    }
}
