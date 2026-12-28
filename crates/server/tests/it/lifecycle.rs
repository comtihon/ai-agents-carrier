//! A process from its start to its end, on a real socket.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::WorkflowDefinition;
use carrier_core::ports::Repository;
use carrier_core::{json, Result, Value};
use carrier_server::app::{App, Background, Base, Extensions, Foundation, Plugin};
use carrier_store::{Store, WorkflowFiles};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::support::Api;

/// System workflows of a carrier without plugins.
const SYSTEM: usize = 4;

/// Tells when it was started and when it ended.
struct Probe(watch::Sender<&'static str>);

#[async_trait]
impl Background for Probe {
    async fn run(&self, stop: CancellationToken) {
        self.0.send_replace("running");
        stop.cancelled().await;
        self.0.send_replace("stopped");
    }
}

struct WithProbe(Arc<Probe>);

#[async_trait]
impl Plugin for WithProbe {
    async fn extend(&self, _: &Base) -> Result<Extensions> {
        Ok(Extensions { background: vec![Arc::clone(&self.0) as _], ..Extensions::default() })
    }
}

#[tokio::test]
async fn it_serves_until_told_to_stop_and_ends_its_work() {
    let (state, mut seen) = watch::channel("idle");
    let plugin = Box::new(WithProbe(Arc::new(Probe(state))));
    let app = App::build(Foundation::memory(&[]).unwrap(), vec![plugin]).await.unwrap();
    let services = Arc::clone(&app.services);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let served = tokio::spawn(app.serve(listener, stop.clone().cancelled_owned()));

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let health: Value = http.get(format!("{url}/health")).send().await.unwrap().json().await.unwrap();
    assert_eq!(health, json!({ "status": "ok" }));
    tokio::time::timeout(Duration::from_secs(5), seen.wait_for(|state| *state == "running")).await.unwrap().unwrap();
    // Housekeeping is seeded without anybody asking for it.
    let mut seeded = 0;
    for _ in 0..500 {
        seeded = services.stored_workflows.list().await.unwrap().len();
        if seeded > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(seeded > 0);

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(20), served).await.unwrap().unwrap().unwrap();
    assert_eq!(*seen.borrow(), "stopped");
    assert!(http.get(format!("{url}/health")).send().await.is_err());
}

type Workflows = Arc<dyn Repository<WorkflowDefinition>>;

/// Start carrier on what the Python version left: people's workflows, one
/// default of its Sentry pack, and no mark that this version knows.
async fn upgrade_from_python(store: Store, workflows: Workflows) {
    let steps = json!([{ "id": "a", "type": "llm", "user_template": "{request}", "output_key": "out" }]);
    let old = [
        json!({ "id": "mine", "name": "Mine", "steps": steps, "owner_id": "ada" }),
        json!({ "id": "sentry-fix-pr", "name": "Edited", "steps": steps, "integration": "sentry",
                "managed_by": "integration:sentry", "default_key": "fix-pr", "pack_version": "1" }),
    ];
    for item in old {
        workflows.put(&serde_json::from_value(item).unwrap()).await.unwrap();
    }
    let before = workflows.list().await.unwrap();
    for start in 0..2 {
        let mut foundation = Foundation::memory(&[]).unwrap();
        foundation.workflows = Arc::clone(&workflows);
        foundation.store = store.clone();
        let running = App::build(foundation, Vec::new()).await.unwrap().start().await.unwrap();
        let mut stored = Vec::new();
        for _ in 0..1000 {
            stored = workflows.list().await.unwrap();
            if stored.iter().filter(|w| w.managed_by.as_deref() == Some("integration:system")).count() >= SYSTEM {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        running.stop().await;
        assert_eq!(stored.len(), before.len() + SYSTEM, "start {start}: {stored:#?}");
        for old in &before {
            assert!(stored.contains(old), "start {start}: {} was changed", old.id);
        }
    }
}

#[tokio::test]
async fn an_upgrade_from_python_adds_the_system_workflows_as_files() {
    let directory = tempfile::tempdir().unwrap();
    let graphs = directory.path().join("graphs");
    upgrade_from_python(Store::memory(), Arc::new(WorkflowFiles::new(&graphs, false))).await;
    assert!(graphs.join("system-data-streams.yaml").exists());
}

#[tokio::test]
async fn an_upgrade_from_python_adds_the_system_workflows_on_mongodb() {
    let Ok(uri) = std::env::var("CARRIER_TEST_MONGO_URI") else {
        assert!(std::env::var_os("CARRIER_REQUIRE_MONGO").is_none(), "CARRIER_TEST_MONGO_URI is not set");
        return;
    };
    let database = format!("carrier_server_upgrade_{}", uuid::Uuid::new_v4().simple());
    let store = Store::mongo(&uri, &database).await.unwrap();
    // Dropped after a failure as well.
    let upgraded = tokio::spawn(upgrade_from_python(store.clone(), store.repository())).await;
    mongodb::Client::with_uri_str(&uri).await.unwrap().database(&database).drop().await.unwrap();
    upgraded.unwrap();
}

/// `carrier check`: what is stored may be older than the rules.
#[tokio::test]
async fn check_reports_every_stored_workflow_that_does_not_compile() {
    let api = Api::new(&[]).await;
    let (_, fine) = carrier_server::cli::report(&api.app).await.unwrap();
    assert!(fine);
    let bad = json!({ "id": "old", "name": "Old", "steps": [{ "id": "a", "type": "no_such_type" }] });
    api.app.services.stored_workflows.put(&serde_json::from_value(bad).unwrap()).await.unwrap();
    let (text, fine) = carrier_server::cli::report(&api.app).await.unwrap();
    assert!(!fine && text.contains("old") && text.contains("no_such_type"), "{text}");
}
