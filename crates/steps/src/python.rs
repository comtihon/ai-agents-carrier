use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::model::DataRef;
use carrier_core::step::{BuildContext, MovedOutput, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{Error, Object, Result};
use carrier_graph::{Node, NodeContext, NodeOutcome};
use serde::Deserialize;

use crate::fields;
use crate::outcome::{Outcome, Output};
use crate::scripts::{missing_script, PythonCall, PythonRunner, PythonSpec};

/// `python`: runs a script and keeps what it assigns to `output`.
pub struct Python {
    runner: PythonRunner,
}

impl Python {
    pub fn new(runner: PythonRunner) -> Self {
        Self { runner }
    }
}

/// What only the step has; a python part of a `combined_datasource` has its own
/// rules for errors.
#[derive(Debug, Deserialize)]
struct Config {
    #[serde(default, deserialize_with = "fields::choice")]
    ignore_errors: Option<bool>,
    /// The older spelling: `false`, written down, chose to go on.
    #[serde(default, deserialize_with = "fields::choice")]
    fail_on_error: Option<bool>,
}

impl Config {
    fn goes_on(&self) -> bool {
        self.ignore_errors.unwrap_or(self.fail_on_error == Some(false))
    }
}

#[async_trait]
impl StepType for Python {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "python", label: "Python", integration: None, trigger: false }
    }

    fn moved_output(&self, step: &Step) -> Option<MovedOutput> {
        let config: Config = step.parse().ok()?;
        (!config.goes_on()).then(|| Output::of(step).error_ends_run())
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, reads_all_state: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let spec: PythonSpec = step.parse()?;
        spec.validate().map_err(|e| Error::Invalid(format!("step '{}': {e}", step.id)))?;
        let ignore_errors = step.parse::<Config>()?.goes_on();
        Ok(Arc::new(PythonNode { output: Output::of(step), spec, ignore_errors, runner: self.runner.clone() }))
    }

    fn admin_only(&self, step: &Step) -> Option<String> {
        // A spec that cannot be read is refused by `build`.
        step.parse::<PythonSpec>().ok().and_then(|spec| spec.admin_only())
    }

    fn inline_script(&self, step: &Step) -> Option<String> {
        step.parse::<PythonSpec>().ok()?.code
    }

    async fn check_references(&self, step: &Step, _: &BuildContext<'_>) -> Result<Vec<String>> {
        let place = format!("step '{}'", step.id);
        Ok(missing_script(&self.runner.library, &step.parse()?, &place).await?.into_iter().collect())
    }
}

struct PythonNode {
    output: Output,
    spec: PythonSpec,
    ignore_errors: bool,
    runner: PythonRunner,
}

#[async_trait]
impl Node for PythonNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match self.execute(&ctx).await {
            Ok(update) => Ok(NodeOutcome::Done(update)),
            Err(error) => self.output.failed_unless(self.ignore_errors, &ctx, error),
        }
    }
}

impl PythonNode {
    async fn execute(&self, ctx: &NodeContext) -> Result<Object> {
        let code = self.runner.library.code(self.spec.script_id.as_deref(), self.spec.code.as_deref()).await?;
        let stream = match &self.spec.stream {
            None => None,
            Some(key) => Some(ctx.state.get(key).and_then(DataRef::of).ok_or_else(|| {
                Error::Invalid(format!(
                    "step '{}' declares `stream: {key}` but state key '{key}' does not hold a data source result \
                     reference",
                    self.output.step
                ))
            })?),
        };
        let call = PythonCall {
            code,
            state: Object::clone(&ctx.state),
            globals: Object::new(),
            stream: stream.as_ref(),
            run_id: &ctx.run_id,
            step_id: ctx.node.clone(),
        };
        let (output, workspace) = self.runner.run(&self.spec, call).await?;
        let mut update = self.output.update(output);
        if self.spec.has_workspace() {
            update.insert(format!("_workspace_{}", self.output.step), workspace.into());
        }
        Ok(update)
    }
}
