use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::DataRef;
use carrier_core::ports::{
    DataStreams, NoUsageLog, ScriptRequest, ScriptRunner, ScriptWorkspace, UsageCount, UsageKey, UsageKind, UsageLog,
    UsageRecord, WorkspaceArchives,
};
use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize;

use super::ScriptLibrary;
use crate::fields;
use crate::sandbox::SandboxRuntime;

/// Longest run of a trusted script that names no limit.
const HOST_TIMEOUT: Duration = Duration::from_secs(3600);

fn sandboxed() -> bool {
    true
}

/// Only an explicit `false` leaves the sandbox.
fn sandbox<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Value::deserialize(d)? != Value::Bool(false))
}

/// The archive a script shares with the agent steps of its run.
#[derive(Debug, Clone, Deserialize)]
struct WorkspaceSpec {
    #[serde(default)]
    bucket: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    exclude: Option<Vec<String>>,
}

/// Fields of everything that runs Python: `python` steps and the python parts
/// of a `combined_datasource`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PythonSpec {
    #[serde(default, deserialize_with = "fields::text")]
    pub script_id: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    pub code: Option<String>,
    /// Name of the data source result `records()` reads.
    #[serde(default, alias = "over", deserialize_with = "fields::text")]
    pub stream: Option<String>,
    #[serde(default = "sandboxed", deserialize_with = "sandbox")]
    sandbox: bool,
    #[serde(default, deserialize_with = "fields::text")]
    sandbox_runtime: Option<String>,
    #[serde(default, deserialize_with = "fields::text")]
    sandbox_image: Option<String>,
    #[serde(default, deserialize_with = "fields::seconds")]
    timeout_seconds: Option<f64>,
    #[serde(default)]
    workspace: Option<WorkspaceSpec>,
}

impl PythonSpec {
    /// Checked on save, so that a script never starts somewhere its author did
    /// not mean.
    pub fn validate(&self) -> Result<()> {
        let runtime = SandboxRuntime::named(self.sandbox_runtime.as_deref())?;
        let Some(workspace) = &self.workspace else { return Ok(()) };
        if workspace.bucket.is_empty() || workspace.path.is_empty() {
            return Err(Error::Invalid("`workspace` needs `bucket` and `path`".into()));
        }
        if !self.sandbox || !runtime.has_workspaces() {
            return Err(Error::Invalid(
                "`workspace` needs a sandboxed step with sandbox_runtime 'docker' or 'k8s'".into(),
            ));
        }
        Ok(())
    }

    pub fn has_workspace(&self) -> bool {
        self.workspace.is_some()
    }

    /// Why only an administrator may save it.
    pub fn admin_only(&self) -> Option<String> {
        (!self.sandbox).then(|| {
            "Python steps that are not isolated require admin permission: 'sandbox: false' runs the code with the \
             backend's credentials and its service-account token. Leave 'sandbox' unset to run isolated, or have an \
             administrator submit this workflow"
                .to_owned()
        })
    }
}

/// A script about to run.
pub(crate) struct PythonCall<'a> {
    pub code: String,
    pub state: Object,
    /// Further names in the script's scope.
    pub globals: Object,
    pub stream: Option<&'a DataRef>,
    pub run_id: &'a str,
    pub step_id: String,
}

/// Runs scripts as their step asks: isolated, in a workspace, or trusted.
#[derive(Clone)]
pub struct PythonRunner {
    pub library: ScriptLibrary,
    sandbox: Arc<dyn ScriptRunner>,
    host: Arc<dyn ScriptRunner>,
    streams: Arc<dyn DataStreams>,
    workspaces: Option<Arc<dyn WorkspaceArchives>>,
    timeout: Duration,
    usage: Arc<dyn UsageLog>,
}

impl PythonRunner {
    /// `host` runs `sandbox: false` scripts; `timeout` is the limit of
    /// sandboxed scripts that name none.
    pub fn new(
        library: ScriptLibrary,
        sandbox: Arc<dyn ScriptRunner>,
        host: Arc<dyn ScriptRunner>,
        streams: Arc<dyn DataStreams>,
        workspaces: Option<Arc<dyn WorkspaceArchives>>,
        timeout: Duration,
    ) -> Self {
        Self { library, sandbox, host, streams, workspaces, timeout, usage: Arc::new(NoUsageLog) }
    }

    /// Tell `usage` which scripts of the library run.
    #[must_use]
    pub fn counted_by(self, usage: Arc<dyn UsageLog>) -> Self {
        Self { usage, ..self }
    }

    /// The script's `output`, and what happened to its workspace.
    pub(crate) async fn run(&self, spec: &PythonSpec, call: PythonCall<'_>) -> Result<(Value, Object)> {
        if let Some(id) = &spec.script_id {
            let key = UsageKey { kind: UsageKind::Script, script_id: Some(id.clone()), ..UsageKey::default() };
            self.usage.record(UsageRecord::now(key, UsageCount::once())).await;
        }
        let workspace = match &spec.workspace {
            None => None,
            Some(workspace) => Some(self.sign(workspace, &call).await?),
        };
        let mut globals = call.globals;
        globals.insert("state".into(), Value::Object(call.state));
        let records = match call.stream {
            None => None,
            Some(reference) => {
                globals.insert("stream_records".into(), json!(reference.items));
                globals.insert("stream_truncated".into(), reference.truncated.into());
                Some(self.streams.read(reference).await?)
            }
        };
        let timeout = spec.timeout_seconds.map(Duration::from_secs_f64);
        let request = ScriptRequest {
            code: call.code,
            globals,
            records,
            timeout: timeout.unwrap_or(if spec.sandbox { self.timeout } else { HOST_TIMEOUT }),
            runtime: spec.sandbox_runtime.clone(),
            image: spec.sandbox_image.clone(),
            workspace: workspace.as_ref().map(|w| w.to_value()),
            run_id: call.run_id.to_owned(),
            step_id: call.step_id,
        };
        match workspace {
            None if spec.sandbox => Ok((self.sandbox.run(request).await?, Object::new())),
            None => Ok((self.host.run(request).await?, Object::new())),
            Some(signed) => {
                let mut done = self.sandbox.run_in_workspace(request).await?;
                done.workspace.insert("path".into(), signed.uri.into());
                Ok((done.output, done.workspace))
            }
        }
    }

    async fn sign(&self, spec: &WorkspaceSpec, call: &PythonCall<'_>) -> Result<ScriptWorkspace> {
        let project = call.state.get("project_id").filter(|p| !p.is_null());
        let project = project.map(carrier_expr::python_str).unwrap_or_default();
        let path = spec.path.replace("{workflow_id}", call.run_id).replace("{project_id}", &project);
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Err(Error::Invalid("`workspace.path` is empty once filled in".into()));
        }
        let archives = self
            .workspaces
            .as_ref()
            .ok_or_else(|| Error::Invalid("workspaces need object storage, which is not configured here".into()))?;
        archives.sign(&spec.bucket, path, spec.exclude.as_deref().unwrap_or_default()).await
    }
}

/// Problems of a step's `script_id`, for `check_references`.
pub(crate) async fn missing_script(library: &ScriptLibrary, spec: &PythonSpec, place: &str) -> Result<Option<String>> {
    let Some(id) = &spec.script_id else { return Ok(None) };
    let found = library.find(id).await?.is_some();
    Ok((!found).then(|| format!("{place}: script '{id}' not found in the library")))
}
