//! Step definitions and the plug-in point for step types.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_graph::Node;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::model::WorkflowDefinition;
use crate::{Error, Object, Result, Value};

/// One step as the author wrote it. Fields every type shares are typed; the
/// rest stay in `config`, which each [`StepType`] parses into its own struct
/// with [`Step::parse`]. Unknown fields survive a round trip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<Vec<RouteDef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loops: Option<u32>,
    /// Retries of transient errors with back-off; absent = no retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryDef>,
    #[serde(flatten)]
    pub config: Object,
}

impl Step {
    /// Parse the type-specific fields. The error names the step and the field.
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_value(Value::Object(self.config.clone()))
            .map_err(|e| Error::Invalid(format!("step '{}' (type={}): {e}", self.id, self.kind)))
    }

    /// The users, by id or email, its `approvers` name.
    pub fn approvers(&self) -> Vec<String> {
        let names = self.config.get("approvers").and_then(Value::as_array).into_iter().flatten();
        names.filter_map(Value::as_str).map(str::to_owned).collect()
    }

    /// Where the step writes its result: `output_key`, else its id.
    pub fn output_key_or_id(&self) -> &str {
        self.output_key.as_deref().filter(|k| !k.is_empty()).unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RouteDef {
    /// `None` = the default route.
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_seconds: Option<Value>,
    #[serde(flatten)]
    pub extra: Object,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetryDef {
    pub max_attempts: u32,
    #[serde(default = "RetryDef::default_initial")]
    pub initial_seconds: u64,
    #[serde(default = "RetryDef::default_max")]
    pub max_seconds: u64,
}

impl RetryDef {
    const fn default_initial() -> u64 {
        5
    }
    const fn default_max() -> u64 {
        300
    }
}

/// How the compiler treats a step type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Traits {
    /// Starts runs; passes its payload through at run time.
    pub trigger: bool,
    /// May declare more than one route.
    pub multi_route: bool,
    /// Exempt from `max_loops`.
    pub uncounted: bool,
    /// Allowed in `on_finish` (never waits for anyone).
    pub on_finish: bool,
    /// May read any state key: every stored output is resolved for it.
    pub reads_all_state: bool,
}

/// What the step-type catalogue (`GET /api/v1/step-types`) shows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepTypeInfo {
    #[serde(rename = "type")]
    pub name: &'static str,
    pub label: &'static str,
    pub integration: Option<&'static str>,
    pub trigger: bool,
}

/// What a step type may look at while it is compiled.
pub struct BuildContext<'a> {
    pub workflow: &'a WorkflowDefinition,
}

/// A step type: the single place that knows how to validate and run it.
///
/// Register implementations in the registry of `carrier-workflow`; nothing
/// else in the code base may match on a type name.
#[async_trait]
pub trait StepType: Send + Sync {
    fn info(&self) -> StepTypeInfo;

    /// Other names this type goes by (`claude-agent` / `langgraph-agent`).
    fn aliases(&self) -> &'static [&'static str] {
        &[]
    }

    fn traits(&self) -> Traits {
        Traits::default()
    }

    /// State keys the step reads without naming them in its config (a `github`
    /// step defaults to the trigger's event); `None` = it may read any key.
    /// Stored outputs behind these keys are resolved before it runs.
    fn implicit_reads(&self, step: &Step, workflow: &WorkflowDefinition) -> Option<Vec<String>> {
        let _ = (step, workflow);
        (!self.traits().reads_all_state).then(Vec::new)
    }

    /// Parse and validate `step`; called on save and on load, so a mistake is
    /// reported before a run starts. The node owns everything it needs.
    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>>;

    /// Why only a caller with ADMIN may save `step`; `None` when WRITE is
    /// enough. Checked on every path that stores a definition.
    fn admin_only(&self, step: &Step) -> Option<String> {
        let _ = step;
        None
    }

    /// Code written on the step itself that belongs in the script library.
    /// Saving a workflow stores it there and sets the step's `script_id`.
    fn inline_script(&self, step: &Step) -> Option<String> {
        let _ = step;
        None
    }

    /// What an earlier version stored for `step` in another shape or in more
    /// cases than this one. `carrier check` reports definitions that read it.
    fn moved_output(&self, step: &Step) -> Option<MovedOutput> {
        let _ = step;
        None
    }

    /// Problems only a lookup can find (an unknown script or data source).
    /// Checked on save after [`Self::build`] succeeded, never on load.
    async fn check_references(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Vec<String>> {
        let _ = (step, ctx);
        Ok(Vec::new())
    }
}

/// Fields of a step's output that no longer exist, or not for every reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedOutput {
    /// The state key the step writes.
    pub key: String,
    pub fields: &'static [&'static str],
    /// What is different, and what to write. Follows "reads <fields>, ".
    pub note: String,
}

/// Whether an earlier execution of this visit may have left effects behind: it
/// was cut off, failed and is retried, suspended, or asked to run again. [`carrier_graph::NodeContext::visit`]
/// cannot tell, because a retried run counts visits from one again.
pub fn is_replay(ctx: &carrier_graph::NodeContext) -> bool {
    ctx.recovered || ctx.attempt > 1 || ctx.resume.is_some() || ctx.scratch.is_some()
}
