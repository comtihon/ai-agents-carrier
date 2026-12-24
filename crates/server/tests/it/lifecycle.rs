//! A process from its start to its end, on a real socket.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{json, Result, Value};
use carrier_server::app::{App, Background, Base, Extensions, Foundation, Plugin};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::support::Api;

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
