//! Default workflows of which there is one per server, not per scope.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{AgentDefinition, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Result};
use carrier_workflow::packs::{
    DefaultState, DefaultWorkflow, Integration, IntegrationDeps, IntegrationScopes, IntegrationWorkflows, Pack,
};

use crate::packs::admin;
use crate::support::{registry, TestAccess, World};

/// Scopes and the server each is on.
struct Brains(Mutex<Vec<(&'static str, &'static str)>>);

#[async_trait]
impl IntegrationScopes for Brains {
    fn name(&self) -> &str {
        "brain"
    }
    fn label(&self) -> &str {
        "Brain"
    }
    async fn active_scope(&self, team: Option<&str>) -> Result<Option<String>> {
        self.configured_scope(team).await
    }
    async fn configured_scope(&self, team: Option<&str>) -> Result<Option<String>> {
        Ok(self.all_scopes().await?.into_iter().find(|s| Some(s.as_str()) == team))
    }
    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(self.0.lock().unwrap().iter().map(|(scope, _)| (*scope).to_owned()).collect())
    }
    async fn server_of(&self, scope: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().iter().find(|(s, _)| *s == scope).map(|(_, server)| (*server).to_owned()))
    }
}

const STEPS: &str = "steps: [{id: a, type: work}]\n";

/// As they were: everything once per scope.
fn old() -> Vec<String> {
    vec![
        format!("default_key: daily\npack_version: 1\n{STEPS}"),
        format!("default_key: embed\npack_version: 1\n{STEPS}"),
    ]
}

fn new() -> Vec<String> {
    vec![
        format!("default_key: daily\npack_version: 2\n{STEPS}"),
        format!("default_key: embed\npack_version: 2\nper_server: true\n{STEPS}"),
        format!("default_key: whole\npack_version: 1\nper_server: true\nsplit_from: daily\n{STEPS}"),
    ]
}

struct Setup {
    world: World,
    brains: Arc<Brains>,
}

impl Setup {
    fn new(brains: &[(&'static str, &'static str)]) -> Self {
        Self { world: World::new(), brains: Arc::new(Brains(Mutex::new(brains.to_vec()))) }
    }

    /// Carrier, started with these files.
    fn service(&self, files: &[String]) -> IntegrationWorkflows {
        let dir = tempfile::tempdir().unwrap();
        for (n, text) in files.iter().enumerate() {
            std::fs::write(Path::new(dir.path()).join(format!("{n}.yaml")), text).unwrap();
        }
        let store = &self.world.store;
        let deps = IntegrationDeps {
            registry: Arc::new(registry(&self.world.script)),
            workflows: Arc::new(store.repository::<WorkflowDefinition>()),
            agents: Arc::new(store.repository::<AgentDefinition>()),
            values: Arc::new(store.key_values()),
            access: Arc::new(TestAccess),
        };
        let pack = Pack::load(dir.path(), "brain");
        assert_eq!(pack.as_ref().unwrap().workflows.len(), files.len());
        IntegrationWorkflows::new(deps, vec![Integration { scopes: self.brains.clone(), pack, offer: None }])
    }

    async fn get(&self, id: &str) -> WorkflowDefinition {
        self.world.store.repository::<WorkflowDefinition>().get(id).await.unwrap().unwrap()
    }

    async fn change(&self, id: &str, enabled: bool, description: &str) {
        let stored = self.get(id).await;
        let changed = WorkflowDefinition { enabled, description: description.into(), ..stored };
        self.world.store.repository::<WorkflowDefinition>().put(&changed).await.unwrap();
    }
}

async fn row(service: &IntegrationWorkflows, team: &str, key: &str) -> DefaultWorkflow {
    let rows = service.defaults(&admin(), "brain", Some(team)).await.unwrap();
    rows.into_iter().find(|row| row.default_key == key).unwrap()
}

#[tokio::test]
async fn there_is_one_per_server() {
    let setup = Setup::new(&[("t1", "s1"), ("t2", "s1"), ("t3", "s2")]);
    let service = setup.service(&new());
    let created = service.seed().await;
    let expected = [
        "brain-daily--t1",
        "brain-embed--t1",
        "brain-whole--t1",
        "brain-daily--t2",
        "brain-daily--t3",
        "brain-embed--t3",
        "brain-whole--t3",
    ];
    assert_eq!(created, expected);
    // Seen from the other brain it is the same one.
    let seen = row(&service, "t2", "embed").await;
    assert_eq!((seen.workflow_id.as_deref(), seen.scope.as_str(), seen.per_server), (Some(expected[1]), "t1", true));
    // Neither a restart, nor deleting it, nor one more brain brings another.
    setup.world.store.repository::<WorkflowDefinition>().delete("brain-embed--t1").await.unwrap();
    setup.brains.0.lock().unwrap().push(("t4", "s1"));
    assert_eq!(setup.service(&new()).seed().await, ["brain-daily--t4"]);
    assert_eq!(row(&service, "t2", "embed").await.state, DefaultState::Missing);
    // Who asks for it, gets it.
    assert_eq!(service.recreate(&admin(), "brain", Some("t2")).await.unwrap().created, ["brain-embed--t2"]);
    let elsewhere = service.recreate(&admin(), "brain", Some("t4")).await.unwrap();
    assert_eq!(json!(elsewhere), json!({"recreated": ["brain-daily--t4"], "created": []}));
}

#[tokio::test]
async fn an_upgrade_changes_no_workflow_and_a_reset_stops_no_work() {
    let setup = Setup::new(&[("t1", "s1"), ("t2", "s1")]);
    assert_eq!(setup.service(&old()).seed().await.len(), 4);
    setup.change("brain-daily--t2", true, "Mine").await;
    setup.change("brain-embed--t2", true, "").await;
    setup.change("brain-embed--t1", false, "Edited").await;
    let service = setup.service(&new());
    // Where the workflow is on that did this work so far.
    assert_eq!(service.seed().await, ["brain-whole--t2"]);
    assert!(!setup.get("brain-whole--t2").await.enabled);
    let daily = setup.get("brain-daily--t2").await;
    assert_eq!((daily.enabled, daily.description.as_str(), daily.pack_version.as_deref()), (true, "Mine", Some("1")));
    let embed = row(&service, "t1", "embed").await;
    assert_eq!((embed.scope.as_str(), embed.enabled, embed.state), ("t2", true, DefaultState::Modified));
    assert_eq!(embed.duplicates, ["brain-embed--t1"]);

    // The other brain's reset leaves both alone.
    let other = service.recreate(&admin(), "brain", Some("t1")).await.unwrap();
    assert_eq!(other.recreated, ["brain-daily--t1"]);
    assert_eq!(setup.get("brain-embed--t1").await.description, "Edited");
    assert_eq!(setup.get("brain-embed--t2").await.pack_version.as_deref(), Some("1"));

    let reset = service.recreate(&admin(), "brain", Some("t2")).await.unwrap();
    assert_eq!(reset.switched_on, ["brain-whole--t2"]);
    assert_eq!(reset.recreated.len(), 3);
    for id in ["brain-whole--t2", "brain-daily--t2", "brain-embed--t2"] {
        assert!(setup.get(id).await.enabled, "{id}");
    }
    // Once: whoever switches it off later is not overruled.
    setup.change("brain-whole--t2", false, "").await;
    let again = service.recreate(&admin(), "brain", Some("t2")).await.unwrap();
    assert!(again.switched_on.is_empty() && !setup.get("brain-whole--t2").await.enabled);
}

#[tokio::test]
async fn work_that_moved_to_another_scope_is_switched_on_there() {
    let setup = Setup::new(&[("t1", "s1"), ("t2", "s1")]);
    setup.service(&old()).seed().await;
    let service = setup.service(&new());
    assert_eq!(service.seed().await, ["brain-whole--t1"]);
    setup.change("brain-daily--t2", true, "").await;
    setup.change("brain-whole--t1", false, "Edited").await;
    let reset = service.recreate(&admin(), "brain", Some("t2")).await.unwrap();
    assert_eq!(reset.switched_on, ["brain-whole--t1"]);
    let whole = setup.get("brain-whole--t1").await;
    assert_eq!((whole.enabled, whole.description.as_str()), (true, "Edited"));
}
