//! GitHub, Sentry, gbrain, Slack, Pub/Sub and definition repositories, through
//! the router, with the services they talk to mocked.

mod access;
mod backup;
mod brain;
mod dependents;
mod events;
mod github;
mod golden;
mod repos;
mod sentry;
mod slack;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;
use carrier_core::ports::{Messaging, RunFilter, RunStore};
use carrier_core::{json, Result, Value};
use carrier_net::jws;
use carrier_server::app::{Foundation, Plugin};
use carrier_server::plugins::integrations::{Endpoints, IntegrationsPlugin};
use carrier_server::plugins::Links;

use crate::support::{Api, Reply};

pub fn plugins(endpoints: Endpoints) -> Vec<Box<dyn Plugin>> {
    vec![Box::new(IntegrationsPlugin::with(Arc::new(Links::default()), endpoints))]
}

async fn api(vars: &[(&str, &str)]) -> Api {
    Api::from(Foundation::memory(vars).unwrap(), plugins(Endpoints::default())).await
}

fn hex_hmac(secret: &str, message: &[u8]) -> String {
    jws::hmac_sha256(secret.as_bytes(), message).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A delivery with exactly this body.
async fn deliver(api: &Api, path: &str, headers: &[(&str, &str)], body: impl Into<Body>) -> Reply {
    let request = headers.iter().fold(Request::post(path), |request, (name, value)| request.header(*name, *value));
    api.send(request.body(body.into()).unwrap()).await
}

/// A workflow that waits for an approval after `trigger`.
fn gated(id: &str, trigger: Option<Value>) -> Value {
    let ask = json!({ "id": "ask", "type": "human_approval", "message": "Go?" });
    let steps: Vec<Value> = trigger.into_iter().chain([ask]).collect();
    json!({ "id": id, "name": id, "steps": steps })
}

async fn save(api: &Api, workflow: Value) {
    api.post("/api/v1/workflows", workflow).await.expect(201);
}

/// The runs of a workflow, once there is one and all of them wait.
async fn waiting_runs(api: &Api, workflow: &str) -> Vec<Value> {
    for _ in 0..500 {
        let listed = runs(api, workflow).await;
        if !listed.is_empty() && listed.iter().all(|run| run["status"] == "waiting_approval") {
            return listed;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("{workflow} has no waiting run: {:?}", runs(api, workflow).await);
}

async fn runs(api: &Api, workflow: &str) -> Vec<Value> {
    stored_runs(&*api.app.services.run_store, workflow).await
}

/// With their outputs, which a listing leaves out.
async fn stored_runs(store: &dyn RunStore, workflow: &str) -> Vec<Value> {
    let filter = RunFilter { workflow_ids: Some(vec![workflow.into()]), limit: 50, ..RunFilter::default() };
    let mut runs = Vec::new();
    for listed in store.list(&filter).await.unwrap().0 {
        runs.push(serde_json::to_value(store.get(&listed.id).await.unwrap()).unwrap());
    }
    runs
}

/// What was posted: channel, thread and body.
type Posted = (String, Option<String>, Value);

/// Slack, as far as the callbacks need it.
#[derive(Default)]
struct Chat(Mutex<Vec<Posted>>, Mutex<Option<Meanwhile>>);

/// What somebody else does while the next message is on its way.
type Meanwhile = futures::future::BoxFuture<'static, ()>;

#[async_trait]
impl Messaging for Chat {
    fn name(&self) -> &'static str {
        "slack"
    }
    async fn post(&self, channel: &str, thread: Option<&str>, body: Value) -> Result<String> {
        let meanwhile = self.1.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        self.0.lock().unwrap().push((channel.into(), thread.map(str::to_owned), body));
        Ok("1700000000.000100".into())
    }
    async fn open_dm(&self, user_id: &str) -> Result<String> {
        Ok(format!("D-{user_id}"))
    }
    async fn email_of(&self, user_id: &str) -> Result<Option<String>> {
        Ok((user_id == "U1").then(|| "Ada@example.com".to_owned()))
    }
    async fn history(&self, _: &str, _: Option<&str>, _: Option<&str>, _: u32) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }
    async fn update(&self, _: &str, _: &str, _: Value) -> Result<()> {
        Ok(())
    }
    async fn delete(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}
