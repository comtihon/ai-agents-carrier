//! Agents as processes of carrier, with the agent server of `scripts/ci`; see
//! `agents_proxy` for how to run it. Needs MongoDB and Python.

use std::path::Path;
use std::time::Duration;

use carrier_core::{json, Value};
use reqwest::Method;
use tokio::time::Instant;

use crate::agents_world::{Carrier, World, PATIENCE};

/// `fake_agent.py`, which takes `seconds` for its task and leaves a file with
/// the name of its port. It writes no log: carrier reads what its agents
/// write, and one that writes after carrier was killed fails at the closed pipe.
fn install(directory: &Path, seconds: u32) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/ci/fake_agent.py");
    let source = std::fs::read_to_string(source).unwrap();
    let begin = "    \"\"\"Report whether";
    assert_eq!(source.matches(begin).count(), 1, "the fake agent has changed");
    let slow =
        format!("    open(os.environ['AGENT_PORT'], 'w').close()\n    __import__('time').sleep({seconds})\n{begin}");
    std::fs::create_dir_all(directory).unwrap();
    let handler = "class Handler(BaseHTTPRequestHandler):\n";
    assert_eq!(source.matches(handler).count(), 1, "the fake agent has changed");
    let quiet = format!("{handler}    def log_message(self, *_) -> None: pass\n");
    let source = source.replace(begin, &slow).replace(handler, &quiet);
    std::fs::write(directory.join("fake_agent.py"), source).unwrap();
}

fn ports(directory: &Path) -> Vec<u16> {
    let names = std::fs::read_dir(directory).unwrap().map(|file| file.unwrap().file_name());
    names.filter_map(|name| name.to_str()?.parse().ok()).collect()
}

async fn carrier(world: &World, agents: &Path) -> Carrier {
    let mut carrier = world.carrier("carrier", None);
    let python = std::env::var("PYTHON_BIN").unwrap_or_else(|_| "python3".into());
    carrier.vars = vec![
        ("CHAT_ENABLED", "true".to_owned()),
        ("LOCAL_AGENT_DIR", agents.to_str().unwrap().to_owned()),
        ("LOCAL_AGENT_COMMAND", format!("{python} fake_agent.py")),
    ];
    carrier.start().await;
    carrier.call(Method::POST, "/agents", json!({ "id": "fake", "name": "Fake", "default_runtime": "local" })).await;
    carrier.workflow("work", "fake").await;
    carrier
}

/// Every agent server that was started has ended.
async fn all_gone(agents: &Path) {
    let begun = Instant::now();
    for port in ports(agents) {
        while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            assert!(begun.elapsed() < Duration::from_secs(20), "the agent at port {port} was left behind");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

const ANSWER: &str = "fake-agent callback=HTTP 200";

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB and Python"]
async fn a_process_does_the_task_and_ends() {
    World::with(|world| async move {
        let agents = world.directory.join("agents");
        install(&agents, 0);
        let mut carrier = carrier(&world, &agents).await;
        let run = carrier.run("work", "x").await;
        let done = carrier.completed(&run).await;
        assert!(done.to_string().contains(ANSWER), "{done}");
        assert_eq!(ports(&agents).len(), 1);
        all_gone(&agents).await;
        carrier.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB and Python"]
async fn a_task_survives_the_death_of_carrier() {
    World::with(|world| async move {
        let agents = world.directory.join("agents");
        install(&agents, 6);
        let mut carrier = carrier(&world, &agents).await;
        let run = carrier.run("work", "x").await;
        let begun = Instant::now();
        while ports(&agents).is_empty() {
            assert!(begun.elapsed() < PATIENCE, "the agent never got its task: {}", carrier.logged());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        carrier.kill().await;
        carrier.start().await;
        let done = carrier.completed(&run).await;
        assert!(done.to_string().contains(ANSWER), "{done}");
        all_gone(&agents).await;

        // Cancelled, and deleted, a run leaves nothing either.
        let run = carrier.run("work", "x").await;
        let started = ports(&agents).len();
        while ports(&agents).len() == started {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        carrier.call(Method::POST, &format!("/workflows/runs/{run}/terminate"), json!({})).await;
        all_gone(&agents).await;
        carrier.stop().await;
    })
    .await;
}

/// The chat asks an agent like a model.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB and Python"]
async fn an_agent_answers_in_the_chat() {
    World::with(|world| async move {
        let agents = world.directory.join("agents");
        install(&agents, 0);
        let mut carrier = carrier(&world, &agents).await;
        let engine = json!({ "value": { "engine": { "kind": "agent", "agent_id": "fake" } } });
        carrier.call(Method::PUT, "/settings/chat", engine).await;
        let request =
            carrier.http.post(carrier.url("/api/v1/chat")).json(&json!({ "message": "hi", "thread_id": "t" }));
        let said = request.send().await.unwrap().text().await.unwrap();
        let events = said.split_terminator("\n\n").filter_map(|line| line.strip_prefix("data: "));
        let events: Vec<Value> = events.map(|event| serde_json::from_str(event).unwrap()).collect();
        let answer: String = events.iter().filter_map(|event| event["content"].as_str()).collect();
        assert!(answer.contains(ANSWER), "{said}\n{}", carrier.logged());
        assert_eq!(events.last().unwrap()["type"], "done");
        assert_eq!(carrier.get("/chat/threads/t").await["status"], "finished");
        let shown = carrier.get("/statistics/agents").await["agents"].clone();
        assert!(shown.as_array().unwrap().iter().all(|agent| agent["steps"] == 0), "{shown}");
        all_gone(&agents).await;
        carrier.stop().await;
    })
    .await;
}
