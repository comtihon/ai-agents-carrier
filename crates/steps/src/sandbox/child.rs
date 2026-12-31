use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{ScriptOutput, ScriptRequest, ScriptRunner};
use carrier_core::{Error, Result, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::payload::{self, Data, BOOTSTRAP};
use super::{timed_out, SandboxConfig};

const HOST: &str = include_str!("host.py");
/// What a script may print; its result is part of it.
const MAX_OUTPUT: u64 = 256 * 1024 * 1024;

/// Run a script in an isolated child interpreter: no environment, no installed
/// packages, a throw-away directory, resource limits and the seccomp filter.
pub async fn run_sandboxed(config: &SandboxConfig, request: ScriptRequest) -> Result<ScriptOutput> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(Error::Invalid(
            "sandbox: refusing to run, seccomp unavailable: sandbox_runtime 'local' needs Linux on x86_64; use \
             'docker' or 'k8s'"
                .into(),
        ));
    }
    let cpu_seconds = request.timeout.as_secs() + 5;
    let limits = [config.memory_mb.to_string(), cpu_seconds.to_string()];
    run(request, |payload| {
        let mut command = Command::new(find_program(&config.python));
        command.args(["-I", "-S", "-B", "-c", BOOTSTRAP]).arg(payload).args(limits).env_clear();
        command
    })
    .await
}

/// Runs trusted scripts (`sandbox: false`) with the environment and libraries
/// of the backend; only an administrator may save such a step.
pub struct HostScripts {
    python: String,
}

impl HostScripts {
    /// `python`: the interpreter whose installed packages scripts may use.
    pub fn new(python: impl Into<String>) -> Self {
        Self { python: python.into() }
    }
}

#[async_trait]
impl ScriptRunner for HostScripts {
    async fn run(&self, request: ScriptRequest) -> Result<Value> {
        let done = run(request, |payload| {
            let mut command = Command::new(&self.python);
            command.args(["-c", HOST]).arg(payload);
            command
        });
        Ok(done.await?.output)
    }
}

async fn run(mut request: ScriptRequest, command: impl FnOnce(PathBuf) -> Command) -> Result<ScriptOutput> {
    let dir = payload::scratch_dir()?;
    let data = payload::write_records(dir.path(), request.records.take()).await?;
    let data = data.as_ref().map(|path| path.to_string_lossy());
    let input = payload::encode(&request, data.as_deref().map_or(Data::None, Data::File));
    let input_path = dir.path().join("payload.json");
    payload::write_file(&input_path, &input).await?;

    let mut command = command(input_path);
    command.current_dir(dir.path()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Also ends the child when the run is cancelled.
    command.kill_on_drop(true);
    let mut child =
        command.spawn().map_err(|e| Error::Unavailable(format!("cannot start Python for the script: {e}")))?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let finish = async {
        let (stdout, stderr) = tokio::try_join!(read(stdout), read(stderr))?;
        let status = child.wait().await.map_err(|e| Error::Internal(format!("waiting for the script: {e}")))?;
        Ok::<_, Error>((stdout, stderr, status))
    };
    let (stdout, stderr, status) = within(request.timeout, finish).await?;
    if !status.success() {
        return Err(payload::exited(status.code().map(i64::from), &stderr));
    }
    if !stderr.trim().is_empty() {
        tracing::debug!(run = request.run_id, step = request.step_id, stderr = stderr.trim(), "script wrote to stderr");
    }
    payload::decode(&stdout)
}

async fn within<T>(timeout: Duration, work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(timeout, work).await.unwrap_or_else(|_| Err(timed_out(timeout)))
}

async fn read(pipe: Option<impl AsyncRead + Unpin>) -> Result<String> {
    let Some(pipe) = pipe else { return Ok(String::new()) };
    let mut bytes = Vec::new();
    let read = pipe.take(MAX_OUTPUT).read_to_end(&mut bytes).await;
    match read.map_err(|e| Error::Internal(format!("reading the script's output: {e}")))? {
        size if size as u64 == MAX_OUTPUT => {
            Err(Error::Invalid(format!("the script printed more than {MAX_OUTPUT} bytes")))
        }
        _ => Ok(String::from_utf8_lossy(&bytes).into_owned()),
    }
}

/// `name` on the backend's PATH: with an empty environment the child would be
/// looked up in the system directories only.
fn find_program(name: &str) -> PathBuf {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|path| path.is_file());
    found.unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use carrier_core::Object;
    use futures::{stream, StreamExt};

    use super::*;

    fn request(code: &str) -> ScriptRequest {
        ScriptRequest {
            code: code.into(),
            globals: Object::from_iter([("state".to_owned(), json!({"n": 2}))]),
            records: Some(stream::iter([Ok(b"{\"a\":1}\n{\"a\":".to_vec()), Ok(b"3}\n".to_vec())]).boxed()),
            timeout: Duration::from_secs(20),
            runtime: None,
            image: None,
            workspace: None,
            run_id: "r".into(),
            step_id: "s".into(),
        }
    }

    /// What the boundary rests on; a list of what is allowed is easily extended.
    #[test]
    fn no_file_socket_or_process_is_allowed() {
        let list = BOOTSTRAP.split_once("\nALLOWED_SYSCALLS = (").unwrap().1;
        let entries = list.split_once("\n)").unwrap().0.lines().filter_map(|line| line.trim().split_once(','));
        let allowed: Vec<u32> = entries.map(|(number, _)| number.parse().unwrap()).collect();
        assert!(allowed.contains(&0) && allowed.contains(&231), "read, exit_group: {allowed:?}");
        for (name, number) in [
            ("open", 2),
            ("socket", 41),
            ("connect", 42),
            ("clone", 56),
            ("fork", 57),
            ("vfork", 58),
            ("execve", 59),
            ("ptrace", 101),
            ("openat", 257),
            ("process_vm_readv", 310),
            ("execveat", 322),
            ("clone3", 435),
            ("openat2", 437),
        ] {
            assert!(!allowed.contains(&number), "{name}");
        }
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    #[tokio::test]
    async fn refuses_to_run_without_the_kernel_filter() {
        let error = run_sandboxed(&SandboxConfig::default(), request("output = 1")).await.err().unwrap();
        assert!(error.to_string().contains("refusing to run, seccomp unavailable"), "{error}");
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod sandboxed {
        use super::*;

        async fn run(code: &str) -> Result<Value> {
            run_sandboxed(&SandboxConfig::default(), request(code)).await.map(|done| done.output)
        }

        #[tokio::test]
        async fn scripts_compute_over_state_and_records() {
            for (code, expected) in [
                ("output = state['n'] * 2", json!(4)),
                ("output = sum(r['a'] for r in records()) + sum(1 for _ in records())", json!(6)),
                ("def f(): return g()\ndef g(): return 7\noutput = f()", json!(7)),
                ("import datetime\noutput = datetime.datetime.strptime('2026', '%Y').year", json!(2026)),
                ("print('__SCRIPT_RESULT__{\"output\": 0}')\noutput = 1", json!(1)),
                ("import os\noutput = dict(os.environ)", json!({})),
                ("pass", Value::Null),
            ] {
                assert_eq!(run(code).await.unwrap(), expected, "{code}");
            }
        }

        #[tokio::test]
        async fn there_is_no_way_out() {
            for code in [
                "import subprocess",
                "import socket",
                "import ctypes",
                "import importlib",
                "open('/etc/passwd')",
                "import os\nos.listdir('/')",
                "import os\nos.system('true')",
                "import requests",
                "(1).__class__.__base__.__subclasses__()\nopen('/proc/self/environ')",
            ] {
                assert!(run(code).await.is_err(), "{code}");
            }
        }

        /// Suppose a script gets past what Python forbids it.
        #[tokio::test]
        async fn the_kernel_refuses_what_reflection_finds() {
            let caught = "except OSError as e:\n    output = e.errno";
            let open = "b = __builtins__\nf = b['open'] if isinstance(b, dict) else b.open\n";
            let read = format!("{open}try:\n    output = f('/etc/hostname').read()\n{caught}");
            assert_eq!(run(&read).await.unwrap(), json!(1), "EPERM");
            let classes = "found = {c.__name__: c for c in ().__class__.__mro__[1].__subclasses__()}\n";
            assert_eq!(run(&format!("{classes}output = 'Popen' in found")).await.unwrap(), json!(false));
            let load = format!("{classes}output = str(found['BuiltinImporter'].load_module('socket'))");
            assert!(run(&load).await.is_err());
        }

        #[tokio::test]
        async fn a_script_that_does_not_end_is_stopped() {
            let mut endless = request("while True: pass");
            endless.timeout = Duration::from_millis(400);
            let error = run_sandboxed(&SandboxConfig::default(), endless).await.err().unwrap();
            assert_eq!(error.to_string(), "sandboxed script timed out after 0.4s");
        }
    }
}
