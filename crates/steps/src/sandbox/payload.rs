use std::path::{Path, PathBuf};

use carrier_core::ports::{ByteStream, ScriptOutput, ScriptRequest};
use carrier_core::{json, Error, Object, Result, Value};
use futures::TryStreamExt;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

pub const BOOTSTRAP: &str = include_str!("bootstrap.py");
pub const WORKSPACE: &str = include_str!("workspace.py");

/// Volumes of a sandbox container with a workspace.
pub const WORKSPACE_DIR: &str = "/workspace";
pub const SCRATCH_DIR: &str = "/scratch";
/// The payload file inside a container.
pub const PAYLOAD_PATH: &str = "/sandbox/payload.json";

const RESULT_MARKER: &str = "__SCRIPT_RESULT__";
const WORKSPACE_MARKER: &str = "__WORKSPACE_RESULT__";
/// Characters of a script's own output quoted in an error.
const TAIL: usize = 2000;

/// How the script gets its records.
#[derive(Clone, Copy)]
pub enum Data<'a> {
    None,
    /// A file that is there already.
    File(&'a str),
    /// A file the bootstrap writes from its stdin.
    Stdin(&'a str),
}

/// The JSON document `bootstrap.py` reads.
pub fn encode(request: &ScriptRequest, data: Data<'_>) -> Vec<u8> {
    let mut payload = json!({ "code": request.code, "globals": request.globals });
    match data {
        Data::None => {}
        Data::File(path) => payload["data_path"] = path.into(),
        Data::Stdin(path) => {
            payload["data_path"] = path.into();
            payload["data_from_stdin"] = true.into();
        }
    }
    if let Some(workspace) = &request.workspace {
        let mut workspace = workspace.clone();
        workspace["dir"] = WORKSPACE_DIR.into();
        workspace["scratch"] = SCRATCH_DIR.into();
        payload["workspace"] = workspace;
    }
    payload.to_string().into_bytes()
}

/// The command of a sandbox container.
pub fn container_command(has_workspace: bool) -> Vec<String> {
    let command: &[&str] = if has_workspace {
        &["python", "-I", "-c", WORKSPACE, PAYLOAD_PATH, BOOTSTRAP]
    } else {
        &["python", "-I", "-S", "-B", "-c", BOOTSTRAP, PAYLOAD_PATH]
    };
    command.iter().map(|part| (*part).to_owned()).collect()
}

/// A throw-away directory, removed when dropped.
pub fn scratch_dir() -> Result<TempDir> {
    tempfile::Builder::new()
        .prefix("script-sandbox-")
        .tempdir()
        .map_err(|e| Error::Unavailable(format!("cannot create a directory for the script: {e}")))
}

pub async fn write_file(path: &Path, content: &[u8]) -> Result<()> {
    tokio::fs::write(path, content)
        .await
        .map_err(|e| Error::Unavailable(format!("cannot write the script's input: {e}")))
}

/// Copy `records` into `dir`, one block in memory at a time.
pub async fn write_records(dir: &Path, records: Option<ByteStream>) -> Result<Option<PathBuf>> {
    let Some(mut records) = records else { return Ok(None) };
    let failed = |e: std::io::Error| Error::Unavailable(format!("cannot copy the data stream for the script: {e}"));
    let path = dir.join("stream.jsonl");
    let mut file = tokio::fs::File::create(&path).await.map_err(failed)?;
    while let Some(block) = records.try_next().await? {
        file.write_all(&block).await.map_err(failed)?;
    }
    file.flush().await.map_err(failed)?;
    Ok(Some(path))
}

/// Read what a finished script printed.
pub fn decode(stdout: &str) -> Result<ScriptOutput> {
    let Some(result) = marked(stdout, RESULT_MARKER) else {
        // The marker is written last, so the reason is usually right here.
        let shown = tail(stdout, 1000);
        let shown = if shown.is_empty() { "(empty)".to_owned() } else { format!("{shown:?}") };
        return Err(Error::Upstream(format!("sandboxed script produced no result marker; output was: {shown}")));
    };
    let workspace = marked(stdout, WORKSPACE_MARKER).and_then(|report| report.as_object().cloned());
    Ok(ScriptOutput { output: result["output"].clone(), workspace: workspace.unwrap_or_default() })
}

/// The error of a script that ended with `code`.
pub fn exited(code: Option<i64>, output: &str) -> Error {
    let report = marked(output, WORKSPACE_MARKER).unwrap_or(Value::Object(Object::new()));
    let why = report["error"].as_str().map_or_else(|| tail(output, TAIL), str::to_owned);
    let code = code.map_or_else(|| "a signal".to_owned(), |code| format!("code {code}"));
    Error::Upstream(format!("sandboxed script exited with {code}: {why}"))
}

/// The JSON behind the last `marker` line. The bootstrap prints it after
/// everything the script printed, so a script cannot forge it.
fn marked(output: &str, marker: &str) -> Option<Value> {
    let line = output.lines().rev().find_map(|line| line.strip_prefix(marker))?;
    serde_json::from_str(line).ok()
}

fn tail(text: &str, limit: usize) -> String {
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(limit);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_marker_line_is_the_result() {
        let printed = "hello\n__SCRIPT_RESULT__{\"output\": 1}\n\n__SCRIPT_RESULT__{\"output\": {\"a\": 2}}\n";
        assert_eq!(decode(printed).unwrap().output, json!({"a": 2}));
        let report = format!("{printed}\n__WORKSPACE_RESULT__{{\"uploaded\": true}}\n");
        assert_eq!(decode(&report).unwrap().workspace["uploaded"], true);
    }

    #[test]
    fn errors_quote_what_the_script_printed() {
        let error = decode("Traceback: boom").err().unwrap().to_string();
        assert_eq!(error, "sandboxed script produced no result marker; output was: \"Traceback: boom\"");
        assert!(decode("").err().unwrap().to_string().ends_with("(empty)"));
        assert_eq!(exited(Some(3), " no seccomp\n").to_string(), "sandboxed script exited with code 3: no seccomp");
        let failed = "x\n__WORKSPACE_RESULT__{\"error\": \"GET workspace archive: HTTP 403\"}";
        assert!(exited(Some(4), failed).to_string().ends_with("code 4: GET workspace archive: HTTP 403"));
    }
}
