//! Agents that are signed in or out on their machine: what a machine says about
//! them, and what becomes of a step that gets one without a login.

use carrier_core::model::Caller;
use carrier_core::ports::{AgentRuntime, AgentTask, Launched};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::model::{SignedIn, TaskStatus};
use crate::pools::{PoolStores, RuntimePools};
use crate::runtimes::{PoolRuntime, PoolTimes, RunnerRuntime};
use crate::testing::{agent_with, Bench};

async fn login(world: &World, agent: &str) -> Option<SignedIn> {
    let runner = world.hub.runners.get("r").await.unwrap().unwrap();
    runner.agent_auth.get(agent).map(|auth| auth.signed_in)
}

/// Say `message` and wait until carrier has read it.
async fn tell(machine: &mut BoxSocket, message: Value) {
    say(machine, message).await;
    say(machine, json!({"id": "sync", "method": "_proxy/none"})).await;
    assert_eq!(next(machine).await["error"]["code"], -32601);
}

#[tokio::test(start_paused = true)]
async fn a_machine_reports_the_logins_of_its_agents() {
    let world = world();
    let runner = add(&world, json!({"id": "r", "name": "box"})).await;
    let agents = json!(["claude", "codex", "gemini"]);
    let at = "2026-12-28T15:00:00.000Z";
    let auth = json!({
        "claude": {"signed_in": "no", "checked_at": at, "email": "someone@example.com"},
        "codex": {"signed_in": "perhaps", "checked_at": "2999-01-01T00:00:00Z"},
        "gemini": "yes",
        "other": {"signed_in": "yes", "checked_at": at},
    });
    let mut machine = connect(&world, &runner, json!({"agents": agents, "agent_auth": auth})).await;
    let stored = world.hub.runners.get("r").await.unwrap().unwrap();
    assert_eq!(stored.agent_auth.keys().collect::<Vec<_>>(), ["claude", "codex"]);
    assert!(stored.agent_auth["codex"].checked_at.unwrap() <= chrono::Utc::now(), "a clock that is ahead");
    assert!(!json!(stored).to_string().contains("example.com"));
    let shown = world.machines.present(&Caller::System, &stored).await.unwrap();
    assert_eq!(shown["agent_auth"]["claude"], json!({"signed_in": "no", "checked_at": "2026-12-28T15:00:00Z"}));
    assert_eq!(shown["agent_auth"]["gemini"], json!({"signed_in": "unknown", "checked_at": null}));
    let versions = world.machines.versions(&Caller::System).await.unwrap();
    assert_eq!(versions["runners"][0]["agent_auth"], shown["agent_auth"]);

    let agents_now = json!({"claude": {"signed_in": "yes", "checked_at": at}});
    tell(&mut machine, json!({"method": "_proxy/agent_auth", "params": {"agents": agents_now}})).await;
    assert_eq!((login(&world, "claude").await, login(&world, "codex").await), (Some(SignedIn::Yes), None));

    // The next proxy is one that does not report logins.
    tell(&mut machine, json!({"method": "_proxy/agent_auth", "params": {"agents": auth}})).await;
    assert_eq!(login(&world, "claude").await, Some(SignedIn::No));
    let _older = connect(&world, &runner, json!({"agents": agents})).await;
    assert_eq!(login(&world, "claude").await, None);
}

/// A connected machine whose agent answers, or asks for a login.
async fn serve(bench: &Bench, sockets: &RunnerSockets, id: &str, signed_in: bool) {
    let fields = json!({"id": id, "name": id, "agents": ["claude"], "labels": {"workspace": "/w"}});
    let runner: Runner = serde_json::from_value(fields).unwrap();
    bench.runners.put(&runner).await.unwrap();
    let (server, mut control) = pipe();
    let (sockets, runner) = (sockets.clone(), shown(&runner));
    let (serving, connected) = (sockets.clone(), runner.clone());
    tokio::spawn(async move { serving.serve_control(&connected, server).await });
    assert!(bench.hub.wait_here(id, Duration::from_secs(5)).await);
    tokio::spawn(async move {
        loop {
            let asked = next(&mut control).await;
            if asked["closed"].is_string() {
                return;
            }
            say(&mut control, json!({"id": asked["id"], "result": {}})).await;
            if asked["method"] != "_proxy/open" {
                continue;
            }
            let (server, agent) = pipe();
            sockets.serve_data(&runner, asked["params"]["connection_id"].as_str().unwrap(), server).await;
            tokio::spawn(answer(agent, signed_in));
        }
    });
}

async fn answer(mut agent: BoxSocket, signed_in: bool) {
    loop {
        let asked = next(&mut agent).await;
        if asked["closed"].is_string() {
            return;
        }
        let body = match asked["method"].as_str() {
            Some("session/new") => json!({"id": asked["id"], "result": {"sessionId": "s"}}),
            Some("session/prompt") if signed_in => json!({"id": asked["id"], "result": {"stopReason": "end_turn"}}),
            Some("session/prompt") => {
                json!({"id": asked["id"], "error": {"code": -32000, "message": "Authentication required"}})
            }
            _ => json!({"id": asked["id"], "result": {}}),
        };
        if agent.send(Frame::Text(body.to_string())).await.is_err() {
            return;
        }
    }
}

fn sockets(bench: &Bench) -> RunnerSockets {
    let client = HttpClient::trusted(HttpOptions::default()).unwrap();
    let settings = Arc::new(bench.store.repository::<RunnerSetting>());
    RunnerSockets::new(bench.hub.clone(), Arc::new(ProxyUpdates::new(bench.hub.clone(), settings, client, "o/proxy")))
}

fn on(bench: &Bench) -> Arc<RunnerRuntime> {
    let (desk, hub, runners) = (bench.desk.clone(), bench.hub.clone(), bench.runners.clone());
    Arc::new(RunnerRuntime::new(desk, hub, runners, "http://carrier", Duration::from_secs(5)))
}

async fn launch(runtime: &dyn AgentRuntime, task: AgentTask) -> Result<Launched> {
    runtime.launch(task, CancellationToken::new()).await
}

const REFUSED: &str = "Claude is not signed in on machine 'airteam-box'. Run `claude auth login` there as the user \
                       that runs acp-web-proxy.";

#[tokio::test(start_paused = true)]
async fn a_step_without_a_login_says_where_to_sign_in() {
    let bench = Bench::new().await;
    serve(&bench, &sockets(&bench), "airteam-box", false).await;
    let fields = json!({
        "protocol": "acp", "default_runtime": "runner", "runner_id": "airteam-box", "acp_agent": "claude",
    });
    let task = bench.task("t", "build", agent_with("coder", fields)).await;
    let error = launch(&*on(&bench), task).await.unwrap_err();
    assert_eq!(error.to_string(), format!("[step 'build'] agent 'coder': {REFUSED}"));
    assert!(!error.is_transient());
}

#[tokio::test(start_paused = true)]
async fn a_pool_step_moves_on_from_a_member_without_a_login() {
    let bench = Bench::new().await;
    let sockets = sockets(&bench);
    // Neither has reported anything, as an older proxy.
    serve(&bench, &sockets, "airteam-box", false).await;
    serve(&bench, &sockets, "desk", true).await;
    let mut members = Vec::new();
    for id in ["airteam-box", "desk"] {
        let agent = json!({
            "name": id, "protocol": "acp", "default_runtime": "runner", "runner_id": id, "acp_agent": "claude",
        });
        bench.agents.put(&agent_with(&format!("on-{id}"), agent)).await.unwrap();
        members.push(json!({"agent_id": format!("on-{id}")}));
    }
    let stores = PoolStores {
        pools: Arc::new(bench.store.repository()),
        assignments: Arc::new(bench.store.repository()),
        agents: bench.agents.clone(),
        runners: bench.runners.clone(),
        runs: bench.desk.runs.clone(),
    };
    let pool = json!({"id": "p", "name": "Pool", "members": members});
    stores.pools.put(&serde_json::from_value(pool).unwrap()).await.unwrap();
    let pools = Arc::new(RuntimePools::new(stores, bench.hub.clone(), Arc::new(Owners)));
    let times = PoolTimes { grace: Duration::from_secs(5), wait: None };
    let runtime = PoolRuntime::new(bench.desk.clone(), pools, on(&bench), times);
    let agent = agent_with("pooled", json!({"protocol": "acp", "default_runtime": "pool", "pool_id": "p"}));

    let task = bench.task("t", "t", agent.clone()).await;
    assert!(matches!(launch(&runtime, task).await.unwrap(), Launched::Finished(_)));
    let record = bench.record("t").await;
    assert_eq!((record.pool.member.as_deref(), record.status), (Some("on-desk"), TaskStatus::Finished));
    let lines = bench.state().await["_agent_progress_t"].to_string();
    assert!(lines.contains("'airteam-box' is not signed in on machine 'airteam-box'; moving to another"), "{lines}");

    // With nobody else the error stands.
    bench.hub.set_here("desk", false);
    bench.runners.delete("desk").await.unwrap();
    let error = launch(&runtime, bench.task("u", "u", agent).await).await.unwrap_err().to_string();
    assert!(error.ends_with(REFUSED), "{error}");
}
