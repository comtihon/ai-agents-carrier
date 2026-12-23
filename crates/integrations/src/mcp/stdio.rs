//! The stdio transport: an MCP server carrier runs as a child process.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{Error, Result, Value};
use carrier_net::mask::mask_text;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;

use super::protocol::{answer, initialize_params, notification, request, Rpc};
use crate::shared::http::ApiResult;

/// Long: `uvx` and `npx` install the server on first use.
const START_TIMEOUT: Duration = Duration::from_secs(300);
const CALL_TIMEOUT: Duration = Duration::from_secs(300);

/// A running server. Dropping it ends the process.
pub(super) struct StdioServer {
    lines: Lines<Box<dyn AsyncBufRead + Send + Sync + Unpin>, Box<dyn AsyncWrite + Send + Sync + Unpin>>,
    /// Killed on drop.
    _child: Child,
}

impl StdioServer {
    /// Start `command` with nothing but `env`, and shake hands.
    pub async fn start(name: &str, command: &str, args: &[String], env: &BTreeMap<String, String>) -> Result<Self> {
        let failed = |why: &str| Error::Unavailable(format!("stdio MCP server '{name}' is not running: {why}"));
        let mut child = Command::new(command)
            .args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| failed(&format!("'{command}' cannot be started: {e}")))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(Error::internal("a child process has no pipes"));
        };
        let server = name.to_owned();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(server, "{}", mask_text(&line));
            }
        });
        let mut lines = Lines::new(Box::new(BufReader::new(stdout)) as Box<_>, Box::new(stdin) as Box<_>);
        match timeout(START_TIMEOUT, lines.handshake()).await {
            Ok(Ok(())) => Ok(Self { lines, _child: child }),
            Ok(Err(error)) => Err(failed(&error.to_string())),
            Err(_) => Err(failed("it did not answer in time")),
        }
    }
}

#[async_trait]
impl Rpc for StdioServer {
    async fn request(&mut self, method: &str, params: Value) -> ApiResult<Value> {
        let late = |_| Error::Unavailable(format!("the MCP server did not answer {method} in time"));
        Ok(timeout(CALL_TIMEOUT, self.lines.call(method, params)).await.map_err(late)??)
    }
}

/// One JSON message per line.
struct Lines<R, W> {
    reader: R,
    writer: W,
    next_id: u64,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Lines<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self { reader, writer, next_id: 1 }
    }

    async fn handshake(&mut self) -> Result<()> {
        self.call("initialize", initialize_params()).await?;
        self.write(&notification("notifications/initialized")).await
    }

    async fn write(&mut self, message: &Value) -> Result<()> {
        let written = async {
            self.writer.write_all(format!("{message}\n").as_bytes()).await?;
            self.writer.flush().await
        };
        written.await.map_err(|e| Error::Unavailable(format!("the MCP server is gone: {e}")))
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&request(id, method, &params)).await?;
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.reader.read_line(&mut line).await;
            if read.map_err(|e| Error::Unavailable(format!("reading from the MCP server failed: {e}")))? == 0 {
                return Err(Error::Unavailable("the MCP server ended".into()));
            }
            // Servers also print banners and send notifications.
            let message = serde_json::from_str(&line).unwrap_or_default();
            if let Some(result) = answer(&message, id) {
                return result;
            }
        }
    }
}
