//! The `carrier` program with a real acp-web-proxy.
//!
//! Needs `CARRIER_TEST_MONGO_URI`, `ACP_WEB_PROXY_DIR` (a built checkout) and
//! `node`:
//!
//! ```text
//! cargo test -p carrier-server --test it agents_proxy -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use carrier_core::{json, Value};
use reqwest::Method;
use tokio::process::{Child, Command};
use tokio::time::Instant;

const PATIENCE: Duration = Duration::from_secs(90);

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear().stdin(Stdio::null()).kill_on_drop(true);
    for name in ["SystemRoot", "PATH", "COMSPEC", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

struct Carrier {
    port: u16,
    database: String,
    log: PathBuf,
    http: reqwest::Client,
    process: Option<Child>,
}

impl Carrier {
    async fn start(&mut self) {
        let log = std::fs::File::options().create(true).append(true).open(&self.log).unwrap();
        let mut command = quiet(env!("CARGO_BIN_EXE_carrier"));
        command.arg("serve").current_dir(self.log.parent().unwrap()).stdout(log.try_clone().unwrap()).stderr(log);
        command.env("PORT", self.port.to_string());
        for (name, value) in [
            ("MONGODB_URI", setting("CARRIER_TEST_MONGO_URI").as_str()),
            ("MONGODB_DATABASE", self.database.as_str()),
            ("WORKFLOW_BACKEND", "mongodb"),
            ("BASE_URL", self.url("").as_str()),
            ("UI_BASE_URL", "http://ui.test"),
            ("INSTANCE_TAKEOVER_ENABLED", "false"),
            ("PROXY_AUTO_UPDATE_ENABLED", "false"),
            // A run that lost its process is taken over within seconds.
            ("RUN_LEASE_TTL_S", "3"),
            ("RUN_HEARTBEAT_S", "1"),
            ("RUN_TAKEOVER_INTERVAL_S", "1"),
            ("RUN_UNOWNED_GRACE_S", "1"),
        ] {
            command.env(name, value);
        }
        self.process = Some(command.spawn().unwrap());
        let up = Instant::now();
        while self.http.get(self.url("/health")).send().await.is_err() {
            assert!(up.elapsed() < PATIENCE, "carrier did not start: {}", self.logged());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// As a node that dies: nothing is said goodbye to.
    async fn kill(&mut self) {
        self.process.take().unwrap().kill().await.unwrap();
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn logged(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> Value {
        let request = self.http.request(method.clone(), self.url(&format!("/api/v1{path}")));
        let request = if body.is_null() { request } else { request.json(&body) };
        let answer = request.send().await.unwrap();
        let status = answer.status();
        let text = answer.text().await.unwrap();
        assert!(status.is_success(), "{method} {path}: {status} {text}\n{}", self.logged());
        serde_json::from_str(&text).unwrap_or_default()
    }

    async fn get(&self, path: &str) -> Value {
        self.call(Method::GET, path, Value::Null).await
    }

    async fn until(&self, path: &str, what: &str, holds: impl Fn(&Value) -> bool) -> Value {
        let begun = Instant::now();
        loop {
            let value = self.get(path).await;
            if holds(&value) {
                return value;
            }
            assert!(begun.elapsed() < PATIENCE, "{path} never {what}: {value}\n{}", self.logged());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// `acp-web-proxy <arguments>`, at home in `home`.
fn proxy(home: &Path, arguments: &[&str]) -> Command {
    let cli = Path::new(&setting("ACP_WEB_PROXY_DIR")).join("dist").join("cli.js");
    let mut command = quiet("node");
    command.arg(cli).args(arguments).arg("--home").arg(home).current_dir(home);
    for name in ["USERPROFILE", "HOME", "APPDATA"] {
        command.env(name, home);
    }
    command
}

async fn proxy_reaches(home: &Path, state: &str) -> Value {
    let begun = Instant::now();
    loop {
        let text = std::fs::read_to_string(home.join("status.json")).unwrap_or_default();
        let status: Value = serde_json::from_str(&text).unwrap_or_default();
        if status["state"] == state {
            return status;
        }
        assert!(begun.elapsed() < PATIENCE, "the proxy never was {state}: {status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The proxy's own fake agent, whose slow answers take long enough to restart
/// carrier meanwhile.
fn fake_agent(home: &Path) -> PathBuf {
    let source = Path::new(&setting("ACP_WEB_PROXY_DIR")).join("test").join("fixtures").join("fake-agent.mjs");
    let source = std::fs::read_to_string(source).unwrap();
    let slow = source.replace("setTimeout(r, 300)", "setTimeout(r, 8000)");
    assert_ne!(source, slow, "the fake agent has changed");
    let path = home.join("fake-agent.mjs");
    std::fs::write(&path, slow).unwrap();
    path
}

async fn run(carrier: &Carrier, workflow: &str, request: &str) -> String {
    let body = json!({ "workflow_id": workflow, "user_request": request });
    let started = carrier.call(Method::POST, "/workflows/runs", body).await;
    started["id"].as_str().unwrap().to_owned()
}

fn finished(run: &Value) -> bool {
    matches!(run["status"].as_str(), Some("completed" | "failed" | "cancelled"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MongoDB, node and a checkout of acp-web-proxy"]
async fn a_real_machine_works_through_a_restart_until_it_is_revoked() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let database = format!("carrier_server_proxy_{}", uuid::Uuid::new_v4().simple());
    let log = directory.path().join("carrier.log");
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut carrier = Carrier { port, database: database.clone(), log, http, process: None };

    // Dropped after a failure as well.
    let tried = tokio::spawn(async move { scenario(&mut carrier, &home).await }).await;
    let mongo = mongodb::Client::with_uri_str(&setting("CARRIER_TEST_MONGO_URI")).await.unwrap();
    mongo.database(&database).drop().await.unwrap();
    tried.unwrap();
}

async fn scenario(carrier: &mut Carrier, home: &Path) {
    carrier.start().await;

    // The machine asks, as `acp-web-proxy install` does.
    let url = carrier.url("");
    let installed = proxy(home, &["install", &url, "--no-service", "--agents", "claude"]).output().await.unwrap();
    assert!(installed.status.success(), "{}", String::from_utf8_lossy(&installed.stderr));
    let agent = fake_agent(home);
    let config = json!({
        "carrier": { "url": url },
        "default_agent": "claude",
        "workspace_root": home.join("work"),
        "policy": { "allow_launch_env": false, "allow_stdio_mcp": false },
        "agents": { "claude": { "command": ["node", agent] } },
    });
    // JSON is YAML.
    std::fs::write(home.join("config.yaml"), config.to_string()).unwrap();
    let output = std::fs::File::create(home.join("proxy.log")).unwrap();
    let mut machine = proxy(home, &["run"]).stdout(output.try_clone().unwrap()).stderr(output).spawn().unwrap();

    // A person approves the number it shows.
    let waiting = proxy_reaches(home, "waiting_for_approval").await;
    assert_eq!(waiting["approve_url"], "http://ui.test/#approve-runner");
    let code = json!({ "code": waiting["code"] });
    let found = carrier.call(Method::POST, "/acp/runners/enrollments/lookup", code.clone()).await;
    assert_eq!(found["agents"], json!(["claude"]));
    let approve = format!("/acp/runners/enrollments/{}/approve", found["id"].as_str().unwrap());
    let approved = carrier.call(Method::POST, &approve, code).await;
    let runner = approved["runner"]["id"].as_str().unwrap().to_owned();
    let agent_id = approved["agents"][0]["id"].as_str().unwrap().to_owned();
    proxy_reaches(home, "connected").await;
    let credentials = std::fs::read_to_string(home.join("credentials.json")).unwrap();
    assert!(credentials.contains("device_key_thumbprint"), "carrier did not take the device key");
    let runner_path = format!("/acp/runners/{runner}");
    carrier.until(&runner_path, "online", |r| r["online"] == true).await;

    let workflow = json!({
        "id": "work",
        "name": "Work",
        "steps": [{ "id": "agent", "type": "langgraph-agent", "agent_id": agent_id, "user_template": "{request}" }],
    });
    carrier.call(Method::POST, "/workflows", workflow).await;

    let first = run(carrier, "work", "chunks=2").await;
    let done = carrier.until(&format!("/workflows/runs/{first}"), "finished", finished).await;
    assert_eq!(done["status"], "completed", "{done}\n{}", carrier.logged());
    let text = done.to_string();
    assert!(text.contains("c0c1") && !text.contains("c1c2"), "the agent did not get the request: {done}");

    // Carrier dies while the agent works; the next process takes both over.
    let sessions = || std::fs::read_dir(home.join("work")).map_or(0, Iterator::count);
    let before = sessions();
    let second = run(carrier, "work", "slow chunks=4").await;
    let begun = Instant::now();
    while sessions() == before {
        assert!(begun.elapsed() < PATIENCE, "the agent never started: {}", carrier.logged());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(carrier.get(&format!("/workflows/runs/{second}")).await["status"], "running");
    carrier.kill().await;
    carrier.start().await;
    let done = carrier.until(&format!("/workflows/runs/{second}"), "finished", finished).await;
    assert_eq!(done["status"], "completed", "{done}\n{}", carrier.logged());
    assert!(done.to_string().contains("c0c1c2c3"), "{done}");

    carrier.call(Method::DELETE, &runner_path, Value::Null).await;
    proxy_reaches(home, "revoked").await;
    machine.kill().await.unwrap();
    carrier.kill().await;
}
