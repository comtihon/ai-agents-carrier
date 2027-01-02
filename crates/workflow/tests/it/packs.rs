use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{
    AgentDefinition, Caller, Grant, GrantAccess, GranteeType, Permission, RunStatus, Visibility, WorkflowDefinition,
};
use carrier_core::ports::{MaintenanceJob, Repository, Versioned};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_workflow::maintenance::{MaintenanceJobs, MaintenanceStep};
use carrier_workflow::packs::{
    system_pack, DefaultState, Integration, IntegrationDeps, IntegrationScopes, IntegrationWorkflows, Pack,
    SystemIntegration,
};
use carrier_workflow::scheduler::schedules_of;

use crate::support::{registry, user, workflow, TestAccess, World};

const SYSTEM_JOBS: [&str; 15] = [
    "agents.volumes",
    "agents.warm_pods",
    "approvals.settle",
    "autoclean.sweep",
    "definition_repos.sync",
    "gbrain.poll_events",
    "github.merge_queue",
    "github.reconcile",
    "github.release_claims",
    "github.wait_checks",
    "quota.queue",
    "runners.proxy_release",
    "runs.orphan_jobs",
    "runs.waiting_agents",
    "streams.sweep",
];

struct Job(&'static str, Mutex<Vec<Object>>);

#[async_trait]
impl MaintenanceJob for Job {
    fn name(&self) -> &'static str {
        self.0
    }

    fn description(&self) -> &'static str {
        "A job"
    }

    async fn run(&self, params: Object) -> Result<Value> {
        self.1.lock().unwrap().push(params);
        Ok(json!({"swept": 2}))
    }
}

pub fn jobs(names: &[&'static str]) -> MaintenanceJobs {
    let mut jobs = MaintenanceJobs::new();
    for name in names {
        jobs.register(Arc::new(Job(name, Mutex::default()))).unwrap();
    }
    jobs
}

/// Configured for the scopes it holds.
#[derive(Default)]
struct Brain(Mutex<Vec<String>>);

#[async_trait]
impl IntegrationScopes for Brain {
    fn name(&self) -> &str {
        "brain"
    }

    fn label(&self) -> &str {
        "Brain"
    }

    fn step_types(&self) -> &'static [&'static str] {
        &["brain"]
    }

    fn step_details(&self, _: &str) -> Object {
        Object::from_iter([("description".to_owned(), json!("asks the brain"))])
    }

    async fn active_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        let own = self.configured_scope(team_id).await?;
        Ok(if own.is_some() { own } else { self.configured_scope(None).await? })
    }

    async fn configured_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        let scope = team_id.unwrap_or("global");
        Ok(self.all_scopes().await?.into_iter().find(|s| s == scope))
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

const NIGHTLY: &str = "
default_key: nightly
pack_version: 2
description: Dreams
steps:
  - {id: t, type: cron, schedule: '0 3 * * *'}
  - {id: dream, type: brain, agent_id: dreamer}
";

struct Setup {
    world: World,
    brain: Arc<Brain>,
    service: IntegrationWorkflows,
}

fn setup(scopes: &[&str]) -> Setup {
    setup_with(scopes, |stored| stored)
}

type Workflows = Arc<dyn Repository<WorkflowDefinition>>;

/// `workflows` makes what the service uses of the plain repository.
fn setup_with(scopes: &[&str], workflows: impl FnOnce(Workflows) -> Workflows) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("nightly.yaml"), NIGHTLY).unwrap();
    std::fs::write(dir.path().join("twice.yaml"), NIGHTLY).unwrap();
    std::fs::write(dir.path().join("broken.yaml"), "default_key: Not Valid\npack_version: 1\nsteps: []").unwrap();
    std::fs::create_dir(dir.path().join("agents")).unwrap();
    std::fs::write(dir.path().join("agents/dreamer.yaml"), "id: dreamer\nname: Dreamer\ntype: claude-agent\n").unwrap();
    let pack = Pack::load(dir.path(), "brain").unwrap();
    assert_eq!((pack.workflows.len(), pack.agents.len()), (1, 1));

    let world = World::new();
    let brain = Arc::new(Brain(Mutex::new(scopes.iter().map(|s| (*s).to_owned()).collect())));
    let deps = IntegrationDeps {
        registry: Arc::new(registry(&world.script)),
        workflows: workflows(Arc::new(world.store.repository::<WorkflowDefinition>())),
        agents: Arc::new(world.store.repository::<AgentDefinition>()),
        values: Arc::new(world.store.key_values()),
        access: Arc::new(TestAccess),
    };
    let integration = Integration { scopes: brain.clone(), pack: Some(pack), offer: None };
    Setup { service: IntegrationWorkflows::new(deps, vec![integration]), world, brain }
}

impl Setup {
    async fn stored(&self, id: &str) -> Option<WorkflowDefinition> {
        self.world.store.repository::<WorkflowDefinition>().get(id).await.unwrap()
    }

    async fn dreamer(&self) -> AgentDefinition {
        self.world.store.repository::<AgentDefinition>().get("dreamer").await.unwrap().unwrap()
    }

    async fn put(&self, workflow: &WorkflowDefinition) {
        self.world.store.repository::<WorkflowDefinition>().put(workflow).await.unwrap();
    }
}

pub fn admin() -> Caller {
    user("eve", &[Permission::Write, Permission::Admin, Permission::SuperAdmin])
}

fn writer() -> Caller {
    user("ada", &[Permission::Write])
}

#[test]
fn every_system_workflow_builds_and_fires() {
    let world = World::new();
    let mut registry = registry(&world.script);
    let jobs = Arc::new(jobs(&SYSTEM_JOBS));
    registry.register(Arc::new(MaintenanceStep::new(Arc::clone(&jobs)))).unwrap();
    let compiler = carrier_workflow::Compiler::new(Arc::new(registry), None);
    let pack = system_pack(&jobs, &[]).unwrap();
    let mut named = Vec::new();
    for item in &pack.workflows {
        assert!(item.enabled && item.definition.keep_runs.is_some_and(|keep| keep <= 10), "{}", item.default_key);
        let definition = workflow(json!({"id": item.default_key, "steps": item.definition.steps}));
        compiler.compile(&definition).unwrap();
        assert_eq!(schedules_of(&definition).unwrap().len(), 1, "{}", item.default_key);
        named.extend(
            item.definition.steps.iter().filter_map(|s| s.config.get("job")).map(|j| j.as_str().unwrap().to_owned()),
        );
    }
    named.sort_unstable();
    assert_eq!(named, SYSTEM_JOBS);

    let some = system_pack(&self::jobs(&["streams.sweep"]), &[]).unwrap();
    assert_eq!(some.workflows.len(), 1);
}

#[test]
fn a_deployment_sets_the_first_interval_of_housekeeping() {
    let every = |pack: &Pack| {
        let trigger = &pack.workflows[0].definition.steps[0];
        (pack.workflows[0].enabled, trigger.config["every"].as_str().unwrap().to_owned())
    };
    let jobs = jobs(&["streams.sweep"]);
    let pack =
        |seconds| system_pack(&jobs, &[("streams.sweep", Duration::from_secs(seconds)), ("absent", Duration::ZERO)]);
    assert_eq!(every(&pack(90).unwrap()), (true, "90s".into()));
    assert_eq!(every(&pack(0).unwrap()), (false, "1h".into()));
}

#[tokio::test]
async fn a_maintenance_step_runs_its_job_and_only_administrators_save_it() {
    let store = World::new();
    let job = Arc::new(Job("streams.sweep", Mutex::default()));
    let mut jobs = MaintenanceJobs::new();
    jobs.register(job.clone()).unwrap();
    assert!(jobs.register(job.clone()).is_err());
    let mut registry = registry(&store.script);
    registry.register(Arc::new(MaintenanceStep::new(Arc::new(jobs)))).unwrap();
    let compiler = carrier_workflow::Compiler::new(Arc::new(registry), None);
    let definition = json!({"id": "wf", "steps": [
        {"id": "sweep", "type": "maintenance", "job": "streams.sweep", "params": {"days": 3}},
        {"id": "other", "type": "maintenance", "job": "unknown"},
    ]});
    let definitions = carrier_workflow::Definitions::new(compiler.clone(), None);
    let refused = definitions.prepare(&writer(), &mut workflow(definition.clone())).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))));
    definitions.prepare(&admin(), &mut workflow(definition.clone())).await.unwrap();

    let world = store.with_compiler(compiler);
    world.save(definition).await;
    let id = world.start_saved("wf").await;
    let run = world.settled(&id).await;
    assert_eq!((run.status, &run.state["sweep"]), (RunStatus::Failed, &json!({"swept": 2})));
    let error = "step 'other': this carrier has no maintenance job 'unknown'; its integration may not be configured";
    assert_eq!(run.state["error"], error);
    assert_eq!(*job.1.lock().unwrap(), [Object::from_iter([("days".to_owned(), json!(3))])]);
}

#[tokio::test]
async fn a_pack_is_seeded_once_and_recreate_resets_it() {
    let setup = setup(&["global"]);
    assert_eq!(setup.service.seed().await, ["brain-nightly"]);
    assert!(setup.service.seed().await.is_empty());
    let mut stored = setup.stored("brain-nightly").await.unwrap();
    assert!(!stored.enabled);
    assert_eq!((stored.name.as_str(), stored.integration.as_deref()), ("nightly", Some("brain")));
    assert_eq!((stored.managed_by.as_deref(), stored.pack_version.as_deref()), (Some("integration:brain"), Some("2")));
    let agents = setup.world.store.repository::<AgentDefinition>();
    let dreamer = agents.get("dreamer").await.unwrap().unwrap();
    assert!(dreamer.created_at.is_some() && dreamer.updated_at.is_some());
    let state = |rows: Vec<carrier_workflow::packs::DefaultWorkflow>| (rows[0].state, rows[0].enabled);
    assert_eq!(state(setup.service.defaults(&admin(), "brain", None).await.unwrap()), (DefaultState::Default, false));

    stored.enabled = true;
    stored.max_concurrency = Some(2);
    stored.approvers = vec!["ann".into()];
    stored.description = "Mine".into();
    setup.put(&stored).await;
    assert_eq!(state(setup.service.defaults(&admin(), "brain", None).await.unwrap()), (DefaultState::Modified, true));
    let result = setup.service.recreate(&admin(), "brain", None).await.unwrap();
    assert_eq!(json!(result), json!({"recreated": ["brain-nightly"], "created": []}));
    let reset = setup.stored("brain-nightly").await.unwrap();
    assert_eq!((reset.description.as_str(), reset.enabled, reset.max_concurrency), ("Dreams", true, Some(2)));
    assert_eq!(reset.approvers, ["ann"]);

    setup.world.store.repository::<WorkflowDefinition>().delete("brain-nightly").await.unwrap();
    assert!(setup.service.seed().await.is_empty());
    assert_eq!(state(setup.service.defaults(&admin(), "brain", None).await.unwrap()), (DefaultState::Missing, false));
    let result = setup.service.recreate(&admin(), "brain", None).await.unwrap();
    assert_eq!(result.created, ["brain-nightly"]);
}

/// Somebody else saves the workflow right after each of the first `races`
/// reads: revokes the grants and switches it on.
struct Contested {
    stored: Workflows,
    races: AtomicI64,
}

#[async_trait]
impl Repository<WorkflowDefinition> for Contested {
    async fn get(&self, id: &str) -> Result<Option<WorkflowDefinition>> {
        Ok(self.get_versioned(id).await?.map(|found| found.item))
    }
    async fn list(&self) -> Result<Vec<WorkflowDefinition>> {
        self.stored.list().await
    }
    async fn find(&self, filter: Object) -> Result<Vec<WorkflowDefinition>> {
        self.stored.find(filter).await
    }
    async fn insert(&self, item: &WorkflowDefinition) -> Result<()> {
        self.stored.insert(item).await
    }
    async fn put(&self, item: &WorkflowDefinition) -> Result<()> {
        self.stored.put(item).await
    }
    async fn replace_if(&self, item: &WorkflowDefinition, field: &str, expected: &Value) -> Result<bool> {
        self.stored.replace_if(item, field, expected).await
    }
    async fn delete(&self, id: &str) -> Result<bool> {
        self.stored.delete(id).await
    }
    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<WorkflowDefinition>>> {
        let found = self.stored.get_versioned(id).await?;
        let racing = self.races.fetch_sub(1, Ordering::SeqCst) > 0;
        if let Some(found) = found.as_ref().filter(|_| racing) {
            let mut saved = found.item.clone();
            saved.ownership.grants.clear();
            saved.enabled = true;
            self.stored.put(&saved).await?;
        }
        Ok(found)
    }
    async fn replace_version(&self, item: &WorkflowDefinition, version: &Value) -> Result<bool> {
        self.stored.replace_version(item, version).await
    }
}

#[tokio::test]
async fn recreating_does_not_undo_a_change_made_meanwhile() {
    let grant = Grant {
        id: "g".into(),
        grantee_type: GranteeType::User,
        grantee_id: "bob".into(),
        grantee_name: None,
        access: GrantAccess::ReadWrite,
        granted_by: None,
        granted_by_name: None,
        granted_at: None,
    };
    for (races, gives_up) in [(1, false), (3, false), (u32::MAX, true)] {
        let setup =
            setup_with(&["global"], |stored| Arc::new(Contested { stored, races: AtomicI64::new(races.into()) }));
        setup.service.seed().await;
        let mut stored = setup.stored("brain-nightly").await.unwrap();
        stored.ownership.grants.push(grant.clone());
        stored.description = "Mine".into();
        setup.put(&stored).await;
        let result = setup.service.recreate(&admin(), "brain", None).await;
        let stored = setup.stored("brain-nightly").await.unwrap();
        assert!(stored.ownership.grants.is_empty(), "{races}: the revoked grant came back");
        assert!(stored.enabled, "{races}: the switch was turned back");
        if gives_up {
            let error = "workflow 'brain-nightly' is being changed by others; try again";
            assert_eq!(result, Err(Error::Conflict(error.into())));
        } else {
            assert_eq!(result.unwrap().recreated, ["brain-nightly"], "{races}");
            assert_eq!(stored.description, "Dreams");
        }
    }
}

#[tokio::test]
async fn a_users_workflow_with_the_same_id_is_left_alone() {
    let setup = setup(&["global"]);
    let mine = setup.world.save(json!({"id": "brain-nightly", "steps": [{"id": "a", "type": "work"}]})).await;
    assert!(setup.service.seed().await.is_empty());
    let result = setup.service.recreate(&admin(), "brain", None).await.unwrap();
    assert!(result.created.is_empty() && result.recreated.is_empty());
    assert_eq!(setup.stored("brain-nightly").await.unwrap().steps, mine.steps);
}

#[tokio::test]
async fn a_team_scope_gets_a_team_workflow() {
    let setup = setup(&["t1"]);
    assert_eq!(setup.service.seed().await, ["brain-nightly--t1"]);
    let stored = setup.stored("brain-nightly--t1").await.unwrap();
    assert_eq!((stored.ownership.visibility, stored.ownership.team_id.as_deref()), (Visibility::Team, Some("t1")));
    // Its agent stays private: the workflow is let in, its team is not.
    let dreamer = setup.dreamer().await.ownership;
    let grantees: Vec<_> = dreamer.grants.iter().map(|g| (g.grantee_type, g.grantee_id.as_str())).collect();
    assert_eq!(
        (dreamer.visibility, dreamer.team_id, grantees),
        (Visibility::Private, None, vec![(GranteeType::Workflow, "brain-nightly--t1")])
    );
}

#[tokio::test]
async fn what_is_for_the_whole_carrier_is_private() {
    let setup = setup(&["global"]);
    setup.service.seed().await;
    let private = |ownership: &carrier_core::model::Ownership| {
        assert_eq!((ownership.visibility, ownership.owner_id.as_deref()), (Visibility::Private, None));
    };
    private(&setup.stored("brain-nightly").await.unwrap().ownership);
    private(&setup.dreamer().await.ownership);
    setup.service.recreate(&admin(), "brain", None).await.unwrap();
    private(&setup.stored("brain-nightly").await.unwrap().ownership);
    assert_eq!(setup.dreamer().await.ownership.grants.len(), 1);

    let copy = setup.service.duplicate(&admin(), "brain-nightly", None).await.unwrap();
    assert_eq!(copy.ownership.visibility, Visibility::Private);
    assert_eq!(setup.dreamer().await.ownership.grants[1].grantee_id, copy.id);
}

#[tokio::test]
async fn defaults_need_an_administrator_and_a_configured_integration() {
    let setup = setup(&[]);
    assert!(setup.service.seed().await.is_empty());
    let forbidden = "Only administrators of the brain integration may manage its workflows";
    assert_eq!(setup.service.defaults(&writer(), "brain", None).await, Err(Error::Forbidden(forbidden.into())));
    assert_eq!(setup.service.recreate(&writer(), "brain", None).await, Err(Error::Forbidden(forbidden.into())));
    let unconfigured = "the Brain integration is not configured for this carrier";
    assert_eq!(setup.service.defaults(&admin(), "brain", None).await, Err(Error::Conflict(unconfigured.into())));
    let unknown = setup.service.defaults(&admin(), "nope", None).await;
    assert_eq!(unknown, Err(Error::NotFound("Unknown integration 'nope'".into())));
}

#[tokio::test]
async fn a_duplicate_is_the_callers_own_and_off() {
    let setup = setup(&["global"]);
    setup.service.seed().await;
    let hidden = setup.service.duplicate(&writer(), "brain-nightly", None).await;
    assert_eq!(hidden, Err(Error::NotFound("Workflow 'brain-nightly' not found".into())));
    let copy = setup.service.duplicate(&admin(), "brain-nightly", None).await.unwrap();
    assert!(copy.id.starts_with("brain-nightly-copy-") && !copy.enabled);
    assert_eq!(
        (copy.name.as_str(), copy.managed_by.as_ref(), copy.default_key.as_ref()),
        ("nightly (copy)", None, None)
    );
    assert_eq!((copy.integration.as_deref(), copy.ownership.owner_id.as_deref()), (Some("brain"), Some("eve")));
    setup.service.recreate(&admin(), "brain", None).await.unwrap();
    assert!(setup.stored(&copy.id).await.is_some());

    setup
        .world
        .save(json!({"id": "plain", "name": "Plain", "steps": [{"id": "a", "type": "work"}],
                               "max_concurrency": 2, "approvers": ["ann"]}))
        .await;
    let copy = setup.service.duplicate(&writer(), "plain", Some(" Better ")).await.unwrap();
    assert_eq!((copy.name.as_str(), copy.integration), ("Better", None));
    assert_eq!((copy.max_concurrency, copy.approvers), (Some(2), vec!["ann".to_owned()]));

    setup.world.save(json!({"id": "chat-work-1", "readonly": true})).await;
    let refused = setup.service.duplicate(&writer(), "chat-work-1", None).await.unwrap_err().to_string();
    assert!(refused.contains("is reserved"), "{refused}");
}

#[tokio::test]
async fn integration_steps_are_offered_only_while_usable() {
    let setup = setup(&[]);
    let offered = |rows: Vec<Object>| rows.into_iter().find(|row| row["type"] == "brain");
    assert_eq!(offered(setup.service.step_catalogue(&admin()).await), None);
    setup.brain.0.lock().unwrap().push("global".into());
    assert_eq!(offered(setup.service.step_catalogue(&writer()).await), None);
    let row = offered(setup.service.step_catalogue(&admin()).await).unwrap();
    let expected = json!({"type": "brain", "label": "brain", "trigger": false, "integration": "brain",
                          "description": "asks the brain", "scope": "global"});
    assert_eq!(json!(row), expected);
    // An integration without step types of its own does not hide the shared ones.
    let rows = setup.service.step_catalogue(&writer()).await;
    assert!(rows.iter().any(|row| row["type"] == "github"));
}

#[tokio::test]
async fn saving_integration_steps_stamps_the_workflow() {
    let setup = setup(&[]);
    let definition = json!({"id": "wf", "steps": [{"id": "a", "type": "brain"}]});
    let mut saved = workflow(definition.clone());
    let inactive = setup.service.stamp(&admin(), &mut saved, None).await;
    assert!(matches!(&inactive, Err(Error::Invalid(m)) if m.contains("not active for this carrier")), "{inactive:?}");
    // Editing something else is possible while the integration is off.
    setup.service.stamp(&admin(), &mut saved, Some(&workflow(definition))).await.unwrap();
    assert_eq!(saved.integration.as_deref(), Some("brain"));

    setup.brain.0.lock().unwrap().push("global".into());
    assert!(matches!(setup.service.stamp(&writer(), &mut saved, None).await, Err(Error::Forbidden(_))));
    setup.service.stamp(&admin(), &mut saved, None).await.unwrap();

    // Without its own steps it stays the integration's; a new one never was.
    let mut plain = workflow(json!({"id": "wf", "integration": "brain", "steps": [{"id": "a", "type": "work"}]}));
    setup.service.stamp(&admin(), &mut plain, Some(&saved)).await.unwrap();
    assert_eq!(plain.integration.as_deref(), Some("brain"));
    setup.service.stamp(&writer(), &mut plain, None).await.unwrap();
    assert_eq!(plain.integration, None);
}

#[tokio::test]
async fn the_system_integration_is_always_there() {
    let world = World::new();
    let deps = IntegrationDeps {
        registry: Arc::new(registry(&world.script)),
        workflows: Arc::new(world.store.repository::<WorkflowDefinition>()),
        agents: Arc::new(world.store.repository::<AgentDefinition>()),
        values: Arc::new(world.store.key_values()),
        access: Arc::new(TestAccess),
    };
    let pack = system_pack(&jobs(&["streams.sweep"]), &[]).unwrap();
    let system = Integration { scopes: Arc::new(SystemIntegration), pack: Some(pack), offer: None };
    let service = IntegrationWorkflows::new(deps, vec![system]);
    assert_eq!(service.seed().await, ["system-data-streams"]);
    let stored = world.store.repository::<WorkflowDefinition>().get("system-data-streams").await.unwrap().unwrap();
    assert!(stored.enabled);
    let hidden = service.duplicate(&writer(), "system-data-streams", None).await;
    assert!(matches!(hidden, Err(Error::NotFound(_))));
}
