//! Serves the sockets machines open.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::Repository;
use carrier_core::{json, Object, Result, Value};
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use tokio::time::{Instant, MissedTickBehavior};

use super::hub::{told_to_close, Orders, Session, CLOSE_SUPERSEDED};
use super::updates::is_commit;
use super::{
    agent_auth, agent_names, authenticate, default_agent, reported, AuthenticatedRunner, ProxyUpdates, RunnerHub,
    RunnerWorkspaces,
};
use crate::acp::{BoxSocket, Frame};
use crate::model::{edit, Runner, UpdateSettings};
use crate::text::clip;

/// The connection a data socket is for is not one carrier asked for.
const CLOSE_UNKNOWN: u16 = 4404;
const PING_EVERY: Duration = Duration::from_secs(20);
const SILENCE: Duration = Duration::from_secs(80);
const SEEN_EVERY: Duration = Duration::from_secs(60);

/// A machine that does not take a frame in this time is gone.
const SEND_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the machine may take to answer a close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the machine took `frame`.
async fn send(socket: &mut BoxSocket, frame: Frame) -> bool {
    matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(frame)).await, Ok(Ok(())))
}

/// Close `socket` and read until the machine has closed too. Dropped earlier,
/// anything the machine still sends resets the connection, and the close code
/// that tells it why may be lost with it.
async fn close(socket: &mut BoxSocket) {
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.close()).await;
    let ended = async { while !matches!(socket.next().await, None | Some(Frame::Close { .. })) {} };
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, ended).await;
}

/// Entry points for the server's two runner socket routes. Authenticate
/// before the upgrade: a refusal with HTTP 403 tells the machine it is
/// revoked, any other failure makes it try again.
#[derive(Clone)]
pub struct RunnerSockets {
    hub: Arc<RunnerHub>,
    updates: Arc<ProxyUpdates>,
    workspaces: RunnerWorkspaces,
}

impl RunnerSockets {
    pub fn new(hub: Arc<RunnerHub>, updates: Arc<ProxyUpdates>, workspaces: RunnerWorkspaces) -> Self {
        Self { hub, updates, workspaces }
    }

    fn runners(&self) -> &dyn Repository<Runner> {
        &*self.hub.runners
    }

    /// The machine behind an `Authorization` header.
    pub async fn authenticate(&self, authorization: Option<&str>) -> Result<AuthenticatedRunner> {
        authenticate(self.runners(), authorization).await
    }

    /// Hand a data socket to the step that waits for it.
    pub async fn serve_data(&self, runner: &AuthenticatedRunner, connection_id: &str, socket: BoxSocket) {
        if let Err(mut socket) = self.hub.offer(&runner.id, connection_id, socket) {
            send(&mut socket, Frame::Close { code: CLOSE_UNKNOWN, reason: "unknown connection".into() }).await;
            close(&mut socket).await;
        }
    }

    /// Serve a control socket until it ends.
    pub async fn serve_control(&self, runner: &AuthenticatedRunner, mut socket: BoxSocket) {
        let (session, Orders { mut messages, mut closing }) = Session::new(&runner.id);
        let _gone = session.gone.clone().drop_guard();
        if !self.hub.attach(&session) {
            send(&mut socket, Frame::Close { code: CLOSE_SUPERSEDED, reason: String::new() }).await;
            close(&mut socket).await;
            return;
        }
        self.seen(&runner.id, true).await;
        tracing::info!(runner = runner.id, name = runner.name, "runner connected");

        let mut ping = tokio::time::interval(PING_EVERY);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (mut heard, mut noted) = (Instant::now(), Instant::now());
        loop {
            tokio::select! {
                code = told_to_close(&mut closing) => {
                    send(&mut socket, Frame::Close { code, reason: String::new() }).await;
                    break;
                }
                frame = socket.next() => {
                    heard = Instant::now();
                    match frame {
                        Some(Frame::Text(text)) => self.received(&session, &text).await,
                        Some(Frame::Ping) => {}
                        Some(Frame::Close { .. }) | None => break,
                    }
                }
                Some(message) = messages.recv() => {
                    if !send(&mut socket, Frame::Text(message.to_string())).await {
                        break;
                    }
                }
                _ = ping.tick() => {
                    if heard.elapsed() > SILENCE || !send(&mut socket, Frame::Ping).await {
                        break;
                    }
                    if self.hub.is_current(&session) {
                        self.announce(&runner.id).await;
                    }
                    if noted.elapsed() >= SEEN_EVERY {
                        noted = Instant::now();
                        self.seen(&runner.id, false).await;
                    }
                }
            }
        }
        // Handed over: whoever waits for an answer must not record a failure.
        if !self.hub.is_retired() {
            session.ended();
        }
        self.hub.detach(&session);
        if !self.hub.is_here(&runner.id) {
            if let Err(error) = self.hub.withdraw(&runner.id).await {
                tracing::warn!(runner = runner.id, %error, "could not withdraw a runner's presence");
            }
            if self.hub.is_here(&runner.id) {
                // It connected again meanwhile, and that was withdrawn too.
                self.announce(&runner.id).await;
            } else {
                self.seen(&runner.id, false).await;
            }
        }
        close(&mut socket).await;
        tracing::info!(runner = runner.id, "runner disconnected");
    }

    async fn announce(&self, runner_id: &str) {
        if let Err(error) = self.hub.announce(runner_id).await {
            tracing::warn!(runner_id, %error, "could not renew a runner's presence");
        }
    }

    async fn seen(&self, runner_id: &str, connected: bool) {
        let now = Utc::now();
        let change = |runner: &mut Runner| {
            runner.last_seen = Some(now);
            if connected {
                runner.connected_at = Some(now);
            }
            true
        };
        match edit(self.runners(), runner_id, change).await {
            Ok(Some(_)) => {}
            // Revoked by another replica, or while it was connecting.
            Ok(None) => self.hub.revoke(runner_id),
            Err(error) => tracing::warn!(runner_id, %error, "could not note a runner's presence"),
        }
    }

    async fn received(&self, session: &Arc<Session>, text: &str) {
        let Ok(message) = serde_json::from_str::<Object>(text).map(Value::Object) else { return };
        if message["method"].is_string() && !self.hub.is_current(session) {
            // A replaced socket still has what the machine said before.
            return;
        }
        let (id, params) = (&message["id"], &message["params"]);
        let runner_id = &session.runner_id;
        let reply = |body: (&str, Value)| {
            if !id.is_null() {
                let _ = session.send(json!({ "jsonrpc": "2.0", "id": id, (body.0): body.1 }));
            }
        };
        match message["method"].as_str() {
            None => session.answered(&message),
            Some("_proxy/register") => match self.register(runner_id, params).await {
                Ok(Some(runner)) => {
                    reply(("result", json!({ "runner_id": runner.id, "name": runner.name })));
                    // The machine answers requests only once it is registered,
                    // and the answer comes through this very loop.
                    if session.is_first_registration() {
                        let (updates, id) = (Arc::clone(&self.updates), runner.id);
                        tokio::spawn(async move { updates.ask_connected(&id).await });
                        let (workspaces, session) = (self.workspaces.clone(), Arc::clone(session));
                        tokio::spawn(async move {
                            session.gone.run_until_cancelled(workspaces.keep_waiting(&session)).await;
                        });
                    }
                }
                Ok(None) => reply((
                    "error",
                    json!({ "code": -32000, "message": "this machine is no longer connected to carrier" }),
                )),
                Err(error) => {
                    tracing::warn!(runner_id, %error, "could not register a runner");
                    reply((
                        "error",
                        json!({ "code": -32603, "message": "could not store the registration; connect again" }),
                    ));
                }
            },
            Some("_proxy/update_status") => {
                if let Err(error) = self.updates.record(runner_id, params).await {
                    tracing::warn!(runner_id, %error, "could not store a runner's update status");
                }
            }
            Some("_proxy/agent_auth") => {
                let change = |runner: &mut Runner| {
                    let said = agent_auth(&params["agents"], &runner.agents);
                    let new = said != runner.agent_auth;
                    runner.set_logins(said);
                    new
                };
                if let Err(error) = edit(self.runners(), runner_id, change).await {
                    tracing::warn!(runner_id, %error, "could not store the logins of a runner's agents");
                }
            }
            Some(method) => reply(("error", json!({ "code": -32601, "message": format!("unknown method {method}") }))),
        }
    }

    /// Store what a machine says about itself.
    async fn register(&self, runner_id: &str, params: &Value) -> Result<Option<Runner>> {
        let change = |runner: &mut Runner| {
            runner.agents = agent_names(&params["agents"]);
            runner.default_agent = default_agent(&params["default_agent"], &runner.agents);
            // A build that does not report logins says nothing.
            runner.set_logins(agent_auth(&params["agent_auth"], &runner.agents));
            let labels = params["labels"].as_object().into_iter().flatten().take(20);
            let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            runner.labels = labels.map(|(k, v)| (clip(k, 64).to_owned(), clip(&text(v), 256).to_owned())).collect();
            if let Some(workspace) = params["workspace"].as_str() {
                runner.labels.insert("workspace".into(), clip(workspace, 512).to_owned());
            }
            for (field, name, max) in [
                (&mut runner.version, "version", 32),
                (&mut runner.hostname, "hostname", 128),
                (&mut runner.os, "os", 32),
                (&mut runner.arch, "arch", 32),
            ] {
                if let Some(value) = reported(&params[name], max) {
                    *field = value;
                }
            }
            runner.tz = reported(&params["tz"], 64).or_else(|| runner.tz.take());
            runner.commit = params["commit"].as_str().filter(|c| is_commit(c)).unwrap_or_default().to_owned();
            // A build that cannot update itself says nothing.
            runner.updates = params["updates"].as_object().map(|updates| UpdateSettings {
                mode: updates.get("mode").and_then(|v| reported(v, 16)).unwrap_or_else(|| "carrier".into()),
                source: updates.get("source").and_then(|v| reported(v, 256)).unwrap_or_default(),
                supervised: updates.get("supervised") == Some(&Value::Bool(true)),
            });
            runner.last_seen = Some(Utc::now());
            true
        };
        edit(self.runners(), runner_id, change).await
    }
}
