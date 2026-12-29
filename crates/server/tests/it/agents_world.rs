//! The `carrier` program and machines with a real acp-web-proxy, for the tests
//! of `agents_proxy` and `agents_machines`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use carrier_core::{json, Value};
use reqwest::Method;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::broadcast;
use tokio::time::Instant;

pub const PATIENCE: Duration = Duration::from_secs(90);

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn quiet(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear().stdin(Stdio::null()).kill_on_drop(true);
    for name in ["SystemRoot", "PATH", "PATHEXT", "COMSPEC", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// What the tests of a file share: a directory and a database, both gone
/// afterwards, whether the test succeeds or not.
pub struct World {
    pub directory: PathBuf,
    database: String,
    http: reqwest::Client,
}

impl World {
    pub async fn with<F: std::future::Future<Output = ()> + Send + 'static>(test: impl FnOnce(Self) -> F) {
        let directory = tempfile::tempdir().unwrap();
        let database = format!("carrier_server_proxy_{}", uuid::Uuid::new_v4().simple());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let world = Self { directory: directory.path().to_owned(), database: database.clone(), http };
        let tried = tokio::spawn(test(world)).await;
        let mongo = mongodb::Client::with_uri_str(&setting("CARRIER_TEST_MONGO_URI")).await.unwrap();
        mongo.database(&database).drop().await.unwrap();
        tried.unwrap();
    }

    /// Another process on the same database, not started yet. `address`: where
    /// machines reach it, when that is not its own port.
    pub fn carrier(&self, name: &str, address: Option<&str>) -> Carrier {
        let port = free_port();
        let own = format!("http://127.0.0.1:{port}");
        Carrier {
            port,
            base_url: address.map_or(own, str::to_owned),
            database: self.database.clone(),
            log: self.directory.join(format!("{name}.log")),
            http: self.http.clone(),
            vars: Vec::new(),
            process: None,
        }
    }
}

pub struct Carrier {
    pub port: u16,
    pub base_url: String,
    /// Besides those every carrier here gets.
    pub vars: Vec<(&'static str, String)>,
    database: String,
    log: PathBuf,
    pub http: reqwest::Client,
    process: Option<Child>,
}

impl Carrier {
    pub async fn start(&mut self) {
        let log = std::fs::File::options().create(true).append(true).open(&self.log).unwrap();
        let mut command = quiet(env!("CARGO_BIN_EXE_carrier"));
        command.arg("serve").current_dir(self.log.parent().unwrap()).stdout(log.try_clone().unwrap()).stderr(log);
        // A console of its own, so that Ctrl+C reaches it and not the test.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        command.env("PORT", self.port.to_string());
        for (name, value) in [
            ("MONGODB_URI", setting("CARRIER_TEST_MONGO_URI").as_str()),
            ("MONGODB_DATABASE", self.database.as_str()),
            ("WORKFLOW_BACKEND", "mongodb"),
            ("BASE_URL", self.base_url.as_str()),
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
        command.envs(self.vars.iter().map(|(name, value)| (name, value)));
        self.process = Some(command.spawn().unwrap());
        let up = Instant::now();
        while self.http.get(self.url("/health")).send().await.is_err() {
            assert!(up.elapsed() < PATIENCE, "carrier did not start: {}", self.logged());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// As a node that dies: nothing is said goodbye to.
    pub async fn kill(&mut self) {
        self.process.take().unwrap().kill().await.unwrap();
    }

    /// As a deployment does it. Returns once the process has ended by itself.
    pub async fn stop(&mut self) {
        let mut process = self.process.take().unwrap();
        let id = process.id().unwrap();
        #[cfg(unix)]
        let mut signal = quiet("kill");
        #[cfg(unix)]
        signal.args(["-TERM", &id.to_string()]);
        #[cfg(windows)]
        let mut signal = quiet("powershell");
        #[cfg(windows)]
        signal.args(["-NoProfile", "-Command", &CTRL_C.replace("{id}", &id.to_string())]).creation_flags(0x0800_0000);
        let sent = signal.output().await.unwrap();
        assert!(sent.status.success(), "{}", String::from_utf8_lossy(&sent.stderr));
        let ended = tokio::time::timeout(Duration::from_secs(45), process.wait()).await;
        let status = ended.unwrap_or_else(|_| panic!("carrier did not stop: {}", self.logged())).unwrap();
        assert!(status.success(), "{status}: {}", self.logged());
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn logged(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    pub async fn call(&self, method: Method, path: &str, body: Value) -> Value {
        let request = self.http.request(method.clone(), self.url(&format!("/api/v1{path}")));
        let request = if body.is_null() { request } else { request.json(&body) };
        let answer = request.send().await.unwrap();
        let status = answer.status();
        let text = answer.text().await.unwrap();
        assert!(status.is_success(), "{method} {path}: {status} {text}\n{}", self.logged());
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub async fn get(&self, path: &str) -> Value {
        self.call(Method::GET, path, Value::Null).await
    }

    pub async fn until(&self, path: &str, what: &str, holds: impl Fn(&Value) -> bool) -> Value {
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

    /// A workflow of one step, done by `agent`.
    pub async fn workflow(&self, id: &str, agent: &str) {
        let step = json!({ "id": "agent", "type": "langgraph-agent", "agent_id": agent, "user_template": "{request}" });
        self.call(Method::POST, "/workflows", json!({ "id": id, "name": id, "fail_on_quota": false, "steps": [step] }))
            .await;
    }

    pub async fn run(&self, workflow: &str, request: &str) -> String {
        let body = json!({ "workflow_id": workflow, "user_request": request });
        let started = self.call(Method::POST, "/workflows/runs", body).await;
        started["id"].as_str().unwrap().to_owned()
    }

    /// The run once it has ended, which must be well.
    pub async fn completed(&self, run: &str) -> Value {
        let over = |run: &Value| matches!(run["status"].as_str(), Some("completed" | "failed" | "cancelled"));
        let done = self.until(&format!("/workflows/runs/{run}"), "finished", over).await;
        assert_eq!(done["status"], "completed", "{done}\n{}", self.logged());
        done
    }
}

#[cfg(windows)]
const CTRL_C: &str = r#"
$k = Add-Type -PassThru -Name K -Namespace C -MemberDefinition '
[DllImport("kernel32.dll")] public static extern bool FreeConsole();
[DllImport("kernel32.dll")] public static extern bool AttachConsole(uint id);
[DllImport("kernel32.dll")] public static extern bool SetConsoleCtrlHandler(IntPtr h, bool add);
[DllImport("kernel32.dll")] public static extern bool GenerateConsoleCtrlEvent(uint e, uint group);'
[void]$k::FreeConsole()
if (-not $k::AttachConsole({id})) { exit 1 }
[void]$k::SetConsoleCtrlHandler([IntPtr]::Zero, $true)
if (-not $k::GenerateConsoleCtrlEvent(0, 0)) { exit 2 }
Start-Sleep -Milliseconds 200
exit 0"#;

/// A computer with acp-web-proxy and a fake agent.
pub struct Machine {
    pub home: PathBuf,
    /// Its runner at carrier.
    pub runner: String,
    /// The agent definition made for it.
    pub agent: String,
    pub process: Child,
}

impl Machine {
    /// Install, start with `command` (`run` or `supervise`) and approve.
    pub async fn connect(carrier: &Carrier, home: &Path, command: &str) -> Self {
        std::fs::create_dir_all(home).unwrap();
        // It asks, as `acp-web-proxy install` does.
        let url = &carrier.base_url;
        let install = ["install", url, "--no-service", "--agents", "claude"];
        let installed = Self::proxy(home, &install).output().await.unwrap();
        assert!(installed.status.success(), "{}", String::from_utf8_lossy(&installed.stderr));
        let config = json!({
            "carrier": { "url": url },
            "default_agent": "claude",
            "workspace_root": home.join("work"),
            "policy": { "allow_launch_env": false, "allow_stdio_mcp": false },
            "agents": { "claude": { "command": ["node", fake_agent(home)] } },
        });
        // JSON is YAML.
        std::fs::write(home.join("config.yaml"), config.to_string()).unwrap();
        let output = std::fs::File::create(home.join("proxy.log")).unwrap();
        let process = Self::proxy(home, &[command]).stdout(output.try_clone().unwrap()).stderr(output).spawn().unwrap();
        let mut machine = Self { home: home.to_owned(), runner: String::new(), agent: String::new(), process };

        // A person approves the number it shows.
        let waiting = machine.reaches("waiting_for_approval").await;
        assert_eq!(waiting["approve_url"], "http://ui.test/#approve-runner");
        let code = json!({ "code": waiting["code"] });
        let found = carrier.call(Method::POST, "/acp/runners/enrollments/lookup", code.clone()).await;
        assert_eq!(found["agents"], json!(["claude"]));
        let approve = format!("/acp/runners/enrollments/{}/approve", found["id"].as_str().unwrap());
        let approved = carrier.call(Method::POST, &approve, code).await;
        approved["runner"]["id"].as_str().unwrap().clone_into(&mut machine.runner);
        approved["agents"][0]["id"].as_str().unwrap().clone_into(&mut machine.agent);
        carrier.until(&machine.path(), "online", |runner| runner["online"] == true).await;
        machine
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

    /// Put a build of commit `sha` where an update looks before it downloads:
    /// this checkout, or one that runs `script`.
    pub async fn install_build(&self, sha: &str, script: Option<&str>) {
        let checkout = PathBuf::from(setting("ACP_WEB_PROXY_DIR"));
        let package = self.home.join("versions").join(sha).join("node_modules").join("acp-web-proxy");
        let dist = package.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        std::fs::write(package.join("package.json"), r#"{ "name": "acp-web-proxy", "type": "module" }"#).unwrap();
        for file in std::fs::read_dir(checkout.join("dist")).unwrap().map(Result::unwrap) {
            std::fs::copy(file.path(), dist.join(file.file_name())).unwrap();
        }
        std::fs::write(dist.join("build-info.json"), json!({ "commit": sha, "version": "9.9.9" }).to_string()).unwrap();
        if let Some(script) = script {
            std::fs::write(dist.join("cli.js"), script).unwrap();
        }
        // Unlike a symlink, a junction needs no privilege on Windows.
        let link = "require('fs').symlinkSync(process.argv[1], process.argv[2], 'junction')";
        let mut node = quiet("node");
        node.args(["-e", link]).arg(checkout.join("node_modules")).arg(package.join("node_modules"));
        assert!(node.status().await.unwrap().success());
    }

    pub fn path(&self) -> String {
        format!("/acp/runners/{}", self.runner)
    }

    pub async fn reaches(&self, state: &str) -> Value {
        let begun = Instant::now();
        let mut read = None;
        loop {
            // Windows lets nobody replace a file that is being read, and the
            // proxy ends when it cannot: read each version once.
            let written = std::fs::metadata(self.home.join("status.json")).and_then(|file| file.modified()).ok();
            if written == read {
                assert!(begun.elapsed() < PATIENCE, "the proxy never was {state}\n{}", self.logged());
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            read = written;
            let text = std::fs::read_to_string(self.home.join("status.json")).unwrap_or_default();
            let status: Value = serde_json::from_str(&text).unwrap_or_default();
            if status["state"] == state {
                return status;
            }
        }
    }

    pub fn logged(&self) -> String {
        std::fs::read_to_string(self.home.join("proxy.log")).unwrap_or_default()
    }

    /// How many prompts its agent got.
    pub fn prompts(&self) -> usize {
        std::fs::read_to_string(self.home.join("prompts")).map_or(0, |text| text.lines().count())
    }

    pub async fn works(&self, prompts: usize) {
        let begun = Instant::now();
        while self.prompts() < prompts {
            assert!(begun.elapsed() < PATIENCE, "the agent never got to work\n{}", self.logged());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Its agent has no quota from now on, or has some again.
    pub fn spend(&self, spent: bool) {
        let file = self.home.join("spent");
        if spent {
            std::fs::write(file, "").unwrap();
        } else {
            std::fs::remove_file(file).unwrap();
        }
    }
}

impl Drop for Machine {
    /// A supervisor that is killed leaves its runner behind.
    fn drop(&mut self) {
        let Some(id) = self.process.id() else { return };
        #[cfg(windows)]
        let ended = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &id.to_string()]).output();
        #[cfg(unix)]
        let ended = std::process::Command::new("kill").args(["-TERM", &id.to_string()]).output();
        if let Err(error) = ended {
            eprintln!("machine {id} was not ended: {error}");
        }
    }
}

/// The proxy's own fake agent. Its slow answers take long enough to restart
/// carrier meanwhile, it notes its prompts, and its quota can be used up.
fn fake_agent(home: &Path) -> PathBuf {
    let source = Path::new(&setting("ACP_WEB_PROXY_DIR")).join("test").join("fixtures").join("fake-agent.mjs");
    let source = std::fs::read_to_string(source).unwrap();
    let prompt = "case \"session/prompt\": {";
    let noting = r#"case "session/prompt": {
      const { appendFileSync, existsSync } = await import("node:fs");
      const near = (name) => new URL(name, import.meta.url);
      appendFileSync(near("prompts"), "1\n");
      if (existsSync(near("spent"))) {
        send({ jsonrpc: "2.0", id: msg.id, error: { code: -32603, message: "Internal error: You've hit your limit" } });
        break;
      }"#;
    assert!(source.contains(prompt) && source.contains("setTimeout(r, 300)"), "the fake agent has changed");
    let path = home.join("fake-agent.mjs");
    std::fs::write(&path, source.replace("setTimeout(r, 300)", "setTimeout(r, 8000)").replace(prompt, noting)).unwrap();
    path
}

/// The address machines know, in front of one carrier or another.
pub struct Balancer {
    pub address: String,
    target: Arc<AtomicU16>,
    cut: broadcast::Sender<()>,
}

impl Balancer {
    pub async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (target, cut) = (Arc::new(AtomicU16::new(0)), broadcast::Sender::new(1));
        let (to, cuts) = (Arc::clone(&target), cut.clone());
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let (port, mut cut) = (to.load(Ordering::SeqCst), cuts.subscribe());
                tokio::spawn(async move {
                    let Ok(mut carrier) = TcpStream::connect(("127.0.0.1", port)).await else { return };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut carrier) => {}
                        _ = cut.recv() => {}
                    }
                });
            }
        });
        Self { address, target, cut }
    }

    /// New connections go to `carrier`; those there are stay.
    pub fn point_at(&self, carrier: &Carrier) {
        self.target.store(carrier.port, Ordering::SeqCst);
    }

    /// Drop every connection.
    pub fn cut(&self) {
        // Nobody may be connected.
        let _ = self.cut.send(());
    }
}
