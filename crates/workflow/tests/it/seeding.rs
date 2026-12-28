//! Default workflows appear once in each place workflows are stored in: the
//! database, or a directory.

use std::path::Path;
use std::sync::Arc;

use carrier_core::json;
use carrier_core::model::{AgentDefinition, WorkflowDefinition};
use carrier_core::ports::{KeyValueStore, Repository};
use carrier_store::WorkflowFiles;
use carrier_workflow::packs::{system_pack, Integration, IntegrationDeps, IntegrationWorkflows, SystemIntegration};
use tempfile::tempdir;

use crate::packs::{admin, jobs};
use crate::support::{registry, workflow, TestAccess, World};

const STREAMS: &str = "system-data-streams";
const ORPHANS: &str = "system-orphan-jobs";
const QUOTA: &str = "system-quota-queue";
const JOBS: [&str; 2] = ["streams.sweep", "runs.orphan_jobs"];

type Workflows = Arc<dyn Repository<WorkflowDefinition>>;

/// A start of carrier with the maintenance jobs `names`.
fn started(world: &World, workflows: &Workflows, names: &[&'static str]) -> IntegrationWorkflows {
    let deps = IntegrationDeps {
        registry: Arc::new(registry(&world.script)),
        workflows: Arc::clone(workflows),
        agents: Arc::new(world.store.repository::<AgentDefinition>()),
        values: Arc::new(world.store.key_values()),
        access: Arc::new(TestAccess),
    };
    let pack = system_pack(&jobs(names), &[]).unwrap();
    let system = Integration { scopes: Arc::new(SystemIntegration), pack: Some(pack), offer: None };
    IntegrationWorkflows::new(deps, vec![system])
}

async fn seed(world: &World, workflows: &Workflows) -> Vec<String> {
    let mut created = started(world, workflows, &JOBS).seed().await;
    created.sort_unstable();
    created
}

fn files(directory: &Path) -> Workflows {
    Arc::new(WorkflowFiles::new(directory, false))
}

fn database(world: &World) -> Workflows {
    Arc::new(world.store.repository::<WorkflowDefinition>())
}

async fn ids(workflows: &Workflows) -> Vec<String> {
    let mut ids: Vec<_> = workflows.list().await.unwrap().into_iter().map(|w| w.id).collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn every_place_gets_the_defaults_once() {
    let (world, directory) = (World::new(), tempdir().unwrap());
    let graphs = directory.path().join("graphs");
    assert_eq!(seed(&world, &files(&graphs)).await, [STREAMS, ORPHANS]);
    assert!(graphs.join(format!("{STREAMS}.yaml")).exists());

    // A deleted one stays deleted at the next start.
    files(&graphs).delete(STREAMS).await.unwrap();
    assert!(seed(&world, &files(&graphs)).await.is_empty());
    assert_eq!(ids(&files(&graphs)).await, [ORPHANS]);

    // Other places: another directory, the database, a new directory of the same name.
    assert_eq!(seed(&world, &files(&directory.path().join("other"))).await, [STREAMS, ORPHANS]);
    assert_eq!(seed(&world, &database(&world)).await, [STREAMS, ORPHANS]);
    std::fs::remove_dir_all(&graphs).unwrap();
    assert_eq!(seed(&world, &files(&graphs)).await, [STREAMS, ORPHANS]);

    // What was created by hand is not created again either.
    files(&graphs).delete(STREAMS).await.unwrap();
    started(&world, &files(&graphs), &JOBS).recreate(&admin(), "system", None).await.unwrap();
    files(&graphs).delete(STREAMS).await.unwrap();
    assert!(seed(&world, &files(&graphs)).await.is_empty());
}

#[tokio::test]
async fn the_marks_of_the_database_keep_their_names() {
    let world = World::new();
    seed(&world, &database(&world)).await;
    let marks = world.store.key_values().keys("integration_packs").await.unwrap();
    assert_eq!(marks, ["system:global:data-streams", "system:global:orphan-jobs"]);
}

/// An installation whose marks did not name the directory yet.
async fn before_directories_had_an_id(directory: &Path) -> World {
    let world = World::new();
    seed(&world, &database(&world)).await;
    let kept = database(&world).get(ORPHANS).await.unwrap().unwrap();
    files(directory).put(&kept).await.unwrap();
    world
}

#[tokio::test]
async fn an_older_directory_does_not_get_back_what_was_deleted() {
    let directory = tempdir().unwrap();
    let world = before_directories_had_an_id(directory.path()).await;
    for _ in 0..2 {
        assert!(seed(&world, &files(directory.path())).await.is_empty());
        assert_eq!(ids(&files(directory.path())).await, [ORPHANS]);
    }
    // One that is new with a later version was never deleted.
    let later = started(&world, &files(directory.path()), &[JOBS[0], JOBS[1], "quota.queue"]);
    assert_eq!(later.seed().await, [QUOTA]);
}

#[tokio::test]
async fn a_failed_one_is_created_at_the_next_start() {
    let (world, directory) = (World::new(), tempdir().unwrap());
    // Marks of the database, which must not count for the directory.
    seed(&world, &database(&world)).await;
    let blocked = directory.path().join(format!(".{ORPHANS}.partial"));
    std::fs::create_dir(&blocked).unwrap();
    let first = seed(&world, &files(directory.path())).await;
    assert!(!first.contains(&ORPHANS.to_owned()));
    std::fs::remove_dir(&blocked).unwrap();
    seed(&world, &files(directory.path())).await;
    assert_eq!(ids(&files(directory.path())).await, [STREAMS, ORPHANS]);
}

#[tokio::test]
async fn replicas_share_a_directory() {
    for _ in 0..20 {
        let (world, directory) = (World::new(), tempdir().unwrap());
        let (one, two) = (files(directory.path()), files(directory.path()));
        let (a, b) = tokio::join!(seed(&world, &one), seed(&world, &two));
        let mut created = [a, b].concat();
        created.sort_unstable();
        assert_eq!(created, [STREAMS, ORPHANS]);
        assert_eq!(ids(&one).await, [STREAMS, ORPHANS]);
        assert!(seed(&world, &one).await.is_empty());
    }
}

/// A ConfigMap, for example.
#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_be_written_still_serves_its_workflows() {
    use std::os::unix::fs::PermissionsExt;
    let (world, directory) = (World::new(), tempdir().unwrap());
    let mode = |mode| std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    let mine = workflow(json!({"id": "mine", "steps": [{"id": "a", "type": "work"}]}));
    files(directory.path()).put(&mine).await.unwrap();
    mode(0o555);
    assert!(seed(&world, &files(directory.path())).await.is_empty());
    assert_eq!(ids(&files(directory.path())).await, ["mine"]);
    let refused = started(&world, &files(directory.path()), &JOBS).recreate(&admin(), "system", None).await;
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("make it writable"), "{error}");
    mode(0o755);
    assert_eq!(seed(&world, &files(directory.path())).await, [STREAMS, ORPHANS]);
}
