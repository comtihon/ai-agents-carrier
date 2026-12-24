use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::RuntimeKind;
use carrier_core::{Error, Result};
use carrier_net::child_env::child_env;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

use super::http::Probe;
use super::{AgentHost, AgentHttp, HostTask, Place, Server};

const TAIL_LINES: usize = 30;
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Agents as child processes of carrier, one per task. They end with it, but
/// not when it is killed: such a process is known by its address only, which
/// is therefore the name of a server here.
pub struct LocalHost {
    dir: Option<PathBuf>,
    command: Vec<String>,
    callback_url: String,
    http: AgentHttp,
    processes: Mutex<HashMap<String, Arc<Process>>>,
}

type Tail = Arc<Mutex<VecDeque<String>>>;

struct Process {
    run_id: String,
    url: String,
    /// Given to it by the task.
    env: BTreeMap<String, String>,
    child: tokio::sync::Mutex<Child>,
    tail: Tail,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep the last lines a process writes. It must be read in any case: a
/// process blocks on a full pipe.
fn follow(output: Option<impl AsyncRead + Send + Unpin + 'static>, tail: &Tail) {
    let Some(output) = output else { return };
    let tail = Arc::clone(tail);
    tokio::spawn(async move {
        let mut lines = BufReader::new(output).split(b'\n');
        while let Ok(Some(line)) = lines.next_segment().await {
            let mut tail = lock(&tail);
            if tail.len() == TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(String::from_utf8_lossy(&line).trim_end().to_owned());
        }
    });
}

#[async_trait]
impl Probe for Process {
    async fn died(&self) -> Option<String> {
        let status = self.child.lock().await.try_wait().ok().flatten()?;
        Some(format!("({status})\n{}", self.tail().await))
    }

    async fn tail(&self) -> String {
        let lines = lock(&self.tail).iter().cloned().collect::<Vec<_>>().join("\n");
        if lines.trim().is_empty() {
            "(no output)".into()
        } else {
            lines
        }
    }
}

impl LocalHost {
    /// `dir`: `LOCAL_AGENT_DIR`, the agent's checkout. `command` starts it
    /// there (`node src/server.js`); arguments are split at white space.
    pub fn new(dir: Option<PathBuf>, command: &str, callback_url: &str, http: AgentHttp) -> Self {
        Self {
            dir,
            command: command.split_whitespace().map(str::to_owned).collect(),
            callback_url: callback_url.to_owned(),
            http,
            processes: Mutex::default(),
        }
    }

    fn dir(&self) -> Result<&Path> {
        let dir = self.dir.as_deref().filter(|d| !d.as_os_str().is_empty()).ok_or_else(|| {
            Error::Invalid(
                "LocalRuntime: no agent directory configured. Set LOCAL_AGENT_DIR to a pi-cloud-agent checkout, or run \
                 the agent with runtime 'docker' / 'k8s'."
                    .into(),
            )
        })?;
        if !dir.is_dir() {
            return Err(Error::Invalid(format!(
                "LocalRuntime: LOCAL_AGENT_DIR '{}' is not a directory.",
                dir.display()
            )));
        }
        Ok(dir)
    }

    async fn end(&self, process: Arc<Process>) {
        self.http.terminate(&process.url).await;
        let mut child = process.child.lock().await;
        if tokio::time::timeout(EXIT_GRACE, child.wait()).await.is_err() {
            if let Err(error) = child.kill().await {
                tracing::warn!(run = process.run_id, %error, "could not stop an agent process");
            }
        }
    }
}

#[async_trait]
impl AgentHost for LocalHost {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Local
    }

    fn callback_url(&self) -> String {
        self.callback_url.clone()
    }

    async fn running(&self, place: Place<'_>) -> Option<Server> {
        let known = lock(&self.processes).get(place.task_id).map(|process| process.url.clone());
        let url = known.or_else(|| place.server.map(str::to_owned))?;
        self.http.is_healthy(&url).await.then(|| Server { name: url.clone(), url })
    }

    async fn start(&self, task: HostTask<'_>) -> Result<Server> {
        let dir = self.dir()?;
        let (program, args) = self
            .command
            .split_first()
            .ok_or_else(|| Error::Invalid("LocalRuntime: LOCAL_AGENT_COMMAND is empty".into()))?;
        self.stop(task.place).await;
        let failed = |e: std::io::Error| {
            let command = self.command.join(" ");
            Error::Upstream(format!("LocalRuntime: failed to start '{command}' in '{}': {e}", dir.display()))
        };
        // Free now; the agent binds it a moment later.
        let port = TcpListener::bind("127.0.0.1:0").await.and_then(|l| l.local_addr()).map_err(failed)?.port();
        let own = [
            ("AGENT_PORT", port.to_string()),
            ("BACKEND_CALLBACK_URL", self.callback_url.clone()),
            ("RUN_ID", task.place.run_id.to_owned()),
        ];
        let extra = task.env.clone().into_iter().chain(own.map(|(name, value)| (name.to_owned(), value)));
        let mut child = Command::new(program)
            .args(args)
            .current_dir(dir)
            .env_clear()
            .envs(child_env(std::env::vars(), extra))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let tail = Tail::default();
        follow(child.stdout.take(), &tail);
        follow(child.stderr.take(), &tail);
        let url = format!("http://127.0.0.1:{port}");
        let process = Arc::new(Process {
            run_id: task.place.run_id.to_owned(),
            url: url.clone(),
            env: task.env,
            child: child.into(),
            tail,
        });
        lock(&self.processes).insert(task.place.task_id.to_owned(), Arc::clone(&process));
        let seconds = task.health_timeout.unwrap_or(task.agent.health_timeout);
        if let Err(error) = self.http.wait_healthy(&url, seconds, Some(&*process)).await {
            self.stop(task.place).await;
            return Err(Error::Upstream(format!("LocalRuntime: agent process {error}")));
        }
        Ok(Server { name: url.clone(), url })
    }

    async fn variable(&self, place: Place<'_>, name: &str) -> Option<String> {
        lock(&self.processes).get(place.task_id)?.env.get(name).cloned()
    }

    async fn stop(&self, place: Place<'_>) {
        let process = lock(&self.processes).remove(place.task_id);
        match (process, place.server) {
            (Some(process), _) => self.end(process).await,
            (None, Some(url)) => self.http.terminate(url).await,
            (None, None) => {}
        }
    }

    async fn cleanup(&self, run_id: &str) -> Result<()> {
        let ended: Vec<Arc<Process>> = {
            let mut processes = lock(&self.processes);
            let of_run = processes.iter().filter(|(_, p)| p.run_id == run_id).map(|(id, _)| id.clone());
            let of_run: Vec<String> = of_run.collect();
            of_run.iter().filter_map(|id| processes.remove(id)).collect()
        };
        for process in ended {
            self.end(process).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use carrier_net::{HttpClient, HttpOptions};
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::testing::agent;

    const PLACE: Place<'static> = Place { run_id: "r", task_id: "t", agent_id: "a", server: None };

    /// Starts this test binary with `args` as the agent.
    fn host(args: &[&str]) -> LocalHost {
        let http = AgentHttp::new(HttpClient::trusted(HttpOptions::default()).unwrap());
        let mut host = LocalHost::new(Some(std::env::temp_dir()), "", "http://carrier", http);
        host.command = vec![std::env::current_exe().unwrap().display().to_string()];
        host.command.extend(args.iter().map(|a| (*a).to_owned()));
        host
    }

    async fn start(host: &LocalHost) -> Result<Server> {
        let agent = agent("a");
        let env = BTreeMap::from([("MARK".to_owned(), "x".to_owned())]);
        host.start(HostTask { place: PLACE, agent: &agent, env, health_timeout: Some(20), volume: None }).await
    }

    /// Not a test: the agent process of the one below.
    #[tokio::test]
    #[ignore = "started by a_process_serves_until_its_run_ends"]
    async fn serve() {
        let Ok(port) = std::env::var("AGENT_PORT") else { return };
        assert_eq!((std::env::var("RUN_ID").as_deref(), std::env::var("MARK").as_deref()), (Ok("r"), Ok("x")));
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).await.unwrap();
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = String::new();
            BufReader::new(&mut socket).read_line(&mut request).await.unwrap();
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await;
            if request.starts_with("POST /terminate") {
                return;
            }
        }
    }

    #[tokio::test]
    async fn a_process_serves_until_its_run_ends() {
        let host = host(&["--exact", "runtimes::local::tests::serve", "--ignored"]);
        let url = start(&host).await.unwrap();
        assert_eq!(host.running(PLACE).await, Some(url));
        assert_eq!(host.variable(PLACE, "MARK").await.as_deref(), Some("x"));
        assert_eq!(host.variable(PLACE, "RUN_ID").await, None);
        assert_eq!(host.running(Place { task_id: "other", ..PLACE }).await, None);
        host.cleanup("another run").await.unwrap();
        assert!(host.running(PLACE).await.is_some());
        host.cleanup("r").await.unwrap();
        assert_eq!(host.running(PLACE).await, None);
    }

    #[tokio::test]
    async fn a_process_that_outlived_carrier_is_found_and_ended_by_its_address() {
        let left = carrier_net::test_server::TestServer::json(carrier_core::json!({})).await;
        let (host, url) = (host(&[]), left.url());
        let place = Place { server: Some(&url), ..PLACE };
        assert_eq!(host.running(place).await.unwrap().url, url);
        host.stop(place).await;
        assert!(left.requests().last().unwrap().starts_with("POST /terminate"));
    }

    #[tokio::test]
    async fn mistakes_are_explained() {
        let mut host = host(&[]);
        host.dir = None;
        let error = start(&host).await.unwrap_err().to_string();
        assert!(error.contains("Set LOCAL_AGENT_DIR"), "{error}");
        host.dir = Some("/no/such/dir".into());
        let error = start(&host).await.unwrap_err().to_string();
        assert!(error.contains("LOCAL_AGENT_DIR '/no/such/dir' is not a directory"), "{error}");
        host.dir = Some(std::env::temp_dir());
        host.command = vec!["no-such-program-anywhere".into()];
        let error = start(&host).await.unwrap_err().to_string();
        assert!(error.contains("failed to start 'no-such-program-anywhere'"), "{error}");
        assert!(lock(&host.processes).is_empty());
    }
}
