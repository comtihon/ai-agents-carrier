use std::time::Duration;

use async_trait::async_trait;

use super::{ByteStream, ToolSpec};
use crate::{Object, Result, Value};

/// A request to start a run, from any trigger.
#[derive(Debug, Clone, Default)]
pub struct StartRun {
    /// The id the run gets. A second request with the same one starts nothing:
    /// it is for a caller that may have died before it learnt of the first.
    pub run_id: Option<String>,
    pub workflow_id: String,
    pub user_request: String,
    /// Initial state besides `request` (`trigger_payload`, `trigger_info`, …).
    pub state: Object,
    pub parent_run_id: Option<String>,
    pub trigger_message_id: Option<String>,
    pub pr_head_dedup_key: Option<String>,
    /// The id of the person who started it by hand.
    pub started_by: Option<String>,
    /// Who does the work of the workflow's agent steps, for this run only.
    pub agent: Option<AgentChoice>,
}

/// An agent and a model chosen for one run. The caller has checked that they
/// may be used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentChoice {
    /// `None` = the agent each step names.
    pub agent_id: Option<String>,
    /// `None` = the model each step or its agent names.
    pub model: Option<String>,
}

/// Starts runs. [`crate::Error::Conflict`] for a disabled workflow or a duplicate.
#[async_trait]
pub trait RunStarter: Send + Sync {
    /// Returns the run id once the run is stored; execution goes on by itself.
    async fn start(&self, request: StartRun) -> Result<String>;

    /// Refuse what [`Self::start`] would refuse whatever is asked: a workflow
    /// that is missing or disabled. Ask before writing anything a run is for.
    async fn check(&self, workflow_id: &str) -> Result<()> {
        let _ = workflow_id;
        Ok(())
    }

    /// What the run shows the person it waits for; `None` when it waits for
    /// nobody.
    async fn card(&self, run_id: &str) -> Result<Option<Object>> {
        let _ = run_id;
        Ok(None)
    }

    /// Cancel a run that waits for a person, because nobody has to answer any
    /// more. `false`: it went on or ended meanwhile.
    async fn withdraw(&self, run_id: &str, reason: &str) -> Result<bool> {
        let _ = (run_id, reason);
        Ok(false)
    }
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

    /// Like [`Self::run`] for a request with a `workspace`
    /// ([`ScriptWorkspace::to_value`]): also returns what happened to it.
    async fn run_in_workspace(&self, request: ScriptRequest) -> Result<ScriptOutput> {
        let _ = request;
        Err(crate::Error::Unavailable("this script runner has no workspaces".into()))
    }
}

/// Pre-signed access to one workspace archive.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ScriptWorkspace {
    pub download_url: String,
    pub upload_url: String,
    pub upload_headers: std::collections::BTreeMap<String, String>,
    /// Globs of paths that are neither compared nor uploaded.
    pub exclude: Vec<String>,
    /// Where the archive is, for people; never a signed URL.
    #[serde(skip_serializing)]
    pub uri: String,
}

impl ScriptWorkspace {
    /// The value of [`ScriptRequest::workspace`].
    pub fn to_value(&self) -> Value {
        crate::json!(self)
    }
}

pub struct ScriptOutput {
    pub output: Value,
    /// `{restore, files, changes, uploaded, bytes}`.
    pub workspace: Object,
}

/// Tools of the configured MCP servers.
#[async_trait]
pub trait McpTools: Send + Sync {
    async fn list(&self) -> Result<Vec<ToolSpec>>;
    /// The tool's raw result (`content`, `structuredContent`, `isError`).
    async fn call(&self, tool: &str, arguments: Object) -> Result<Value>;
    /// The server that offers `tool`, as far as it is known.
    fn server_of(&self, tool: &str) -> Option<String> {
        let _ = tool;
        None
    }
}

/// A chat provider (`slack`).
#[async_trait]
pub trait Messaging: Send + Sync {
    fn name(&self) -> &'static str;
    /// Post to a channel, or into a thread; the message id.
    async fn post(&self, channel: &str, thread: Option<&str>, body: Value) -> Result<String>;
    async fn open_dm(&self, user_id: &str) -> Result<String>;
    /// The email of a person there, `None` when it is not known.
    async fn email_of(&self, user_id: &str) -> Result<Option<String>> {
        let _ = user_id;
        Ok(None)
    }
    async fn history(
        &self,
        channel: &str,
        thread: Option<&str>,
        oldest: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Value>>;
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
    /// What is known about an operation without calling it, as `workflow_id`
    /// sees it. [`crate::Error::NotFound`] for an unknown source or operation,
    /// [`crate::Error::Forbidden`] when the workflow may not call it.
    async fn describe(&self, source: &str, operation: &str, workflow_id: &str) -> Result<OperationInfo> {
        let _ = workflow_id;
        Err(crate::Error::Unavailable(format!("operation '{operation}' of data source '{source}' cannot be described")))
    }
}

/// Facts about one operation of a data source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OperationInfo {
    pub source_name: String,
    /// Upper-case HTTP verb, or what stands for it.
    pub method: String,
    /// Deletes, or is marked `destructive`: needs an approval.
    pub destructive: bool,
    /// Writes values computed by model-written code (tier-2 sheet binding).
    pub generated_write: bool,
    /// Parameters declared `array`: a list value is one argument, not a loop.
    pub array_params: Vec<String>,
    /// Byte ceiling of one result of this source.
    pub max_result_bytes: Option<u64>,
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
