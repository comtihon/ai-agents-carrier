//! Runs a login script in a child process.
//!
//! The engine has no memory limit, and what it does when memory or its native
//! stack runs out ends the process. In a child that is only a failed login
//! script, and one that cannot be interrupted is killed.

use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::script::{on_own_thread, Call};

const ARGUMENT: &str = "login-script-worker";
/// A role mapping needs a few kilobytes; the rest is room for the engine and
/// its thread.
#[cfg(target_os = "linux")]
const MAX_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
/// More than any valid decision takes.
const MAX_ANSWER_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Job {
    source: String,
    call: Call,
    timeout: Duration,
}

type Answer = Result<String, String>;

/// Do the work of a login script process, if this process was started as one.
///
/// Call it first thing in `main`, before anything else is set up, and return
/// when it is `true`. Only then may [`super::LoginConfig::worker`] name this
/// program.
pub fn serve_login_script_worker() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(OsStr::new(ARGUMENT)) {
        return false;
    }
    let answer = limit_resources().and_then(|()| {
        let job: Job = serde_json::from_reader(std::io::stdin().lock()).map_err(|e| e.to_string())?;
        let thread = on_own_thread(job.source.into(), job.call, job.timeout, |answer| answer);
        thread.map_err(|e| format!("cannot start: {e}"))?.join().map_err(|_| "the script engine failed".to_owned())?
    });
    // Without an answer the other side reports the failure.
    if let Ok(answer) = serde_json::to_vec(&answer) {
        let _ = std::io::stdout().lock().write_all(&answer);
    }
    true
}

#[cfg(target_os = "linux")]
fn limit_resources() -> Result<(), String> {
    use rustix::process::{setrlimit, Resource, Rlimit};
    let limit = |resource, bytes| {
        setrlimit(resource, Rlimit { current: Some(bytes), maximum: Some(bytes) })
            .map_err(|e| format!("cannot limit the script's memory: {e}"))
    };
    limit(Resource::Data, MAX_MEMORY_BYTES)?;
    // A dump would hold the user's claims.
    limit(Resource::Core, 0)
}

/// Elsewhere only the process boundary and the time limit protect carrier.
#[cfg(not(target_os = "linux"))]
#[expect(clippy::unnecessary_wraps, reason = "fails on Linux")]
fn limit_resources() -> Result<(), String> {
    Ok(())
}

/// Have `program` do `call`. The process is killed when this is dropped.
pub(super) async fn run(program: &Path, source: &str, call: Call, timeout: Duration) -> Answer {
    let job = serde_json::to_vec(&Job { source: source.to_owned(), call, timeout }).map_err(|e| e.to_string())?;
    let mut command = tokio::process::Command::new(program);
    // The script's process has no business with carrier's secrets.
    command.arg(ARGUMENT).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    // Windows processes do not start without it.
    command.envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root))).kill_on_drop(true);
    let failed = |e: std::io::Error| format!("cannot start the script process: {e}");
    let mut child = command.spawn().map_err(failed)?;
    if let Some(mut stdin) = child.stdin.take() {
        // One that ended early gives no answer either.
        let _ = stdin.write_all(&job).await;
    }
    let mut answer = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(MAX_ANSWER_BYTES + 1).read_to_end(&mut answer).await.map_err(failed)?;
    }
    if answer.len() as u64 > MAX_ANSWER_BYTES {
        return Err("onLogin returned too much".into());
    }
    serde_json::from_slice(&answer).unwrap_or_else(|_| Err("the script ran out of memory or nested too deeply".into()))
}
