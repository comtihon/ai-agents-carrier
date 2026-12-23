use std::time::Duration;

use async_trait::async_trait;

use super::{ByteStream, ToolSpec};
use crate::{Object, Result, Value};

/// A request to start a run, from any trigger.
#[derive(Debug, Clone, Default)]
pub struct StartRun {
    pub workflow_id: String,
    pub user_request: String,
    /// Initial state besides `request` (`trigger_payload`, `trigger_info`, …).
    pub state: Object,
    pub parent_run_id: Option<String>,
    pub trigger_message_id: Option<String>,
    pub pr_head_dedup_key: Option<String>,
}

/// Starts runs. [`crate::Error::Conflict`] for a disabled workflow or a duplicate.
#[async_trait]
pub trait RunStarter: Send + Sync {
    /// Returns the run id once the run is stored; execution goes on by itself.
    async fn start(&self, request: StartRun) -> Result<String>;
}

pub struct ScriptRequest {
    pub code: String,
    /// Variables in scope: `state`, `parts`, …
    pub globals: Object,
    /// JSON lines offered to the script as `records()`.
    pub records: Option<ByteStream>,
    pub timeout: Duration,
    pub runtime: Option<String>,
    pub image: Option<String>,
    pub workspace: Option<Value>,
    pub run_id: String,
    pub step_id: String,
}

/// Runs a Python script in isolation and returns its `output`.
#[async_trait]
pub trait ScriptRunner: Send + Sync {
    async fn run(&self, request: ScriptRequest) -> Result<Value>;
}

/// Tools of the configured MCP servers.
#[async_trait]
pub trait McpTools: Send + Sync {
    async fn list(&self) -> Result<Vec<ToolSpec>>;
    /// The tool's raw result (`content`, `structuredContent`, `isError`).
    async fn call(&self, tool: &str, arguments: Object) -> Result<Value>;
}

/// A chat provider (`slack`).
#[async_trait]
pub trait Messaging: Send + Sync {
    fn name(&self) -> &'static str;
    /// Post to a channel, or into a thread; the message id.
    async fn post(&self, channel: &str, thread: Option<&str>, body: Value) -> Result<String>;
    async fn open_dm(&self, user_id: &str) -> Result<String>;
    async fn history(&self, channel: &str, thread: Option<&str>, oldest: Option<&str>, limit: u32) -> Result<Vec<Value>>;
    async fn update(&self, channel: &str, message_id: &str, body: Value) -> Result<()>;
    async fn delete(&self, channel: &str, message_id: &str) -> Result<()>;
}

/// Calls operations of registered data sources.
#[async_trait]
pub trait DataSources: Send + Sync {
    /// Run an operation for a workflow. The records go to the blob store; the
    /// result is a stream reference, or the records with `inline`.
    async fn call(&self, call: DataSourceCall) -> Result<Value>;
    async fn is_destructive(&self, source: &str, operation: &str) -> Result<bool>;
    /// What a destructive call would affect, without doing it.
    async fn preview(&self, call: DataSourceCall) -> Result<Value>;
    /// Records of a stream reference as JSON lines.
    async fn records(&self, reference: &Value) -> Result<ByteStream>;
}

#[derive(Debug, Clone)]
pub struct DataSourceCall {
    pub source: String,
    pub operation: String,
    pub params: Object,
    pub limit: Option<u64>,
    pub inline: bool,
    pub run_id: String,
    pub step_id: String,
    pub workflow_id: String,
}

/// Secrets by configuration name, read at time of use.
#[async_trait]
pub trait SecretSource: Send + Sync {
    async fn get(&self, name: &str) -> Result<Option<String>>;
}

/// A housekeeping task. Never scheduled by code: a system workflow's `cron`
/// trigger starts a run whose `maintenance` step calls it by name, so it is
/// visible, editable, retryable and can be switched off like any workflow.
#[async_trait]
pub trait MaintenanceJob: Send + Sync {
    /// Stable name used in workflow definitions: `github.wait_checks`.
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    /// One idempotent pass; the returned summary becomes the step's output.
    async fn run(&self, params: Object) -> Result<Value>;
}
