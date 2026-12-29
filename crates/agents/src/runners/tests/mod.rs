//! Fixtures; the tests are in a file per concern.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::AgentDefinition;
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::{HttpClient, HttpOptions};
use carrier_store::memory::MemoryStore;
use futures::{SinkExt, StreamExt};

mod enrollment;
mod logins;
mod machines;
mod restarts;
mod sockets;
mod updates;
mod workspaces;

use super::*;
use crate::acp::{pipe, BoxSocket, Frame};
use crate::model::RunnerEnrollment;
use crate::ports::{DeviceKey, DeviceKeys, KnownMachines, SignedRequest};
use crate::testing::Owners;

/// Keys are `{"kty": name}`; a proof is `{name}/{method}/{url}/{token}`.
struct Keys;

#[async_trait]
impl DeviceKeys for Keys {
    fn parse(&self, jwk: &Object) -> Result<DeviceKey> {
        let name = jwk.get("kty").and_then(Value::as_str).ok_or_else(|| Error::Invalid("no key".into()))?;
        Ok(DeviceKey { jwk: BTreeMap::from([("kty".into(), name.into())]), thumbprint: format!("t-{name}") })
    }
    async fn verify(&self, r: &SignedRequest<'_>, thumbprint: &str) -> Result<()> {
        let expected = format!("{}/{}/{}/{}", thumbprint.trim_start_matches("t-"), r.method, r.url, r.token);
        (r.proof == expected).then_some(()).ok_or_else(|| Error::Unauthorized("bad proof".into()))
    }
}

struct Listed;

#[async_trait]
impl KnownMachines for Listed {
    async fn find(&self, thumbprint: &str) -> Result<Option<Runner>> {
        let approved_by = Some("repo:x".to_owned());
        Ok((thumbprint == "t-listed").then(|| Runner {
            id: "build-box".into(),
            name: "Build box".into(),
            approved_by,
            ..Runner::default()
        }))
    }
}

struct World {
    store: MemoryStore,
    hub: Arc<RunnerHub>,
    updates: Arc<ProxyUpdates>,
    sockets: RunnerSockets,
    machines: Machines,
    enrollments: Enrollments,
}

fn world() -> World {
    world_with("http://127.0.0.1:1")
}

fn world_with(github: &str) -> World {
    let store = MemoryStore::new();
    let requests = Arc::new(store.repository::<RunnerEnrollment>());
    world_of(store, requests, github)
}

fn world_of(store: MemoryStore, requests: Arc<dyn Repository<RunnerEnrollment>>, github: &str) -> World {
    let runners: Arc<dyn Repository<Runner>> = Arc::new(store.repository::<Runner>());
    let hub = Arc::new(RunnerHub::new("here", runners.clone(), Arc::new(store.leases())));
    let client = HttpClient::trusted(HttpOptions::default()).unwrap();
    let mut updates = ProxyUpdates::new(hub.clone(), Arc::new(store.repository::<RunnerSetting>()), client, "o/proxy");
    updates.api = github.into();
    let updates = Arc::new(updates);
    let agents = Arc::new(store.repository::<AgentDefinition>());
    World {
        sockets: RunnerSockets::new(
            hub.clone(),
            updates.clone(),
            RunnerWorkspaces::new(hub.clone(), Arc::new(store.runs())),
        ),
        machines: Machines::new(hub.clone(), updates.clone(), agents, Arc::new(Owners), vec![]),
        enrollments: Enrollments::new(
            requests,
            runners,
            Arc::new(Keys),
            Some(Arc::new(Listed)),
            Duration::from_secs(600),
        ),
        store,
        hub,
        updates,
    }
}

async fn add(world: &World, fields: Value) -> Runner {
    let runner: Runner = serde_json::from_value(fields).unwrap();
    world.hub.runners.put(&runner).await.unwrap();
    runner
}

/// As if `runner` had shown its credential.
fn shown(runner: &Runner) -> AuthenticatedRunner {
    AuthenticatedRunner(runner.clone())
}

/// What carrier says next, apart from the list of workspaces to keep, which
/// comes at any time and has its own tests.
async fn next(socket: &mut BoxSocket) -> Value {
    loop {
        let message = next_of_all(socket).await;
        if message["method"] != "_proxy/keep_workspaces" {
            return message;
        }
        say(socket, json!({ "id": message["id"], "result": { "kept": 0 } })).await;
    }
}

async fn next_of_all(socket: &mut BoxSocket) -> Value {
    loop {
        match socket.next().await {
            Some(Frame::Text(text)) => return serde_json::from_str(&text).unwrap(),
            Some(Frame::Ping) => {}
            other => return json!({ "closed": format!("{other:?}") }),
        }
    }
}

async fn say(socket: &mut BoxSocket, message: Value) {
    socket.send(Frame::Text(message.to_string())).await.unwrap();
}

/// Connect `runner`; the machine's end of its control socket.
async fn connect(world: &World, runner: &Runner, register: Value) -> BoxSocket {
    let (server, mut machine) = pipe();
    let (sockets, runner) = (world.sockets.clone(), shown(runner));
    tokio::spawn(async move { sockets.serve_control(&runner, server).await });
    say(&mut machine, json!({"jsonrpc": "2.0", "id": "register", "method": "_proxy/register", "params": register}))
        .await;
    assert_eq!(next(&mut machine).await["id"], "register");
    machine
}
