//! `combined_datasource`: a pipeline of data source calls and scripts as one
//! step.

mod looping;
mod run;
mod spec;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::ports::{DataSources, DataStreams};
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Result};
use carrier_graph::{Node, NodeContext, NodeOutcome};

use crate::outcome::{Outcome, Output};
use crate::scripts::{missing_script, PythonRunner};
use crate::StreamLimits;
use run::Pipeline;
use spec::{Level, Part, PartKind};

/// `combined_datasource`: fetches and filters through several parts in order.
pub struct CombinedDatasource {
    tools: Tools,
}

/// What parts are run with.
#[derive(Clone)]
struct Tools {
    sources: Arc<dyn DataSources>,
    streams: Arc<dyn DataStreams>,
    python: PythonRunner,
    limits: StreamLimits,
}

impl CombinedDatasource {
    pub fn new(
        sources: Arc<dyn DataSources>,
        streams: Arc<dyn DataStreams>,
        python: PythonRunner,
        limits: StreamLimits,
    ) -> Self {
        Self { tools: Tools { sources, streams, python, limits } }
    }

    async fn check_part(&self, place: &str, part: &Part, workflow_id: &str) -> Result<Option<String>> {
        match &part.kind {
            PartKind::Source(call) => {
                match self.tools.sources.describe(&call.source, &call.operation, workflow_id).await {
                    Ok(info) if info.destructive => Ok(Some(format!(
                        "{place}: operation '{}' is destructive; combined_datasource only acquires data -- use a \
                     data_source step (it has the approval gate)",
                        call.operation
                    ))),
                    Ok(_) => Ok(None),
                    Err(Error::NotFound(why) | Error::Forbidden(why)) => Ok(Some(format!("{place}: {why}"))),
                    Err(error) => Err(error),
                }
            }
            PartKind::Python(spec) => missing_script(&self.tools.python.library, spec, place).await,
            PartKind::Nested(_) => Ok(None),
        }
    }
}

#[async_trait]
impl StepType for CombinedDatasource {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "combined_datasource", label: "Combined Data Source", integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { reads_all_state: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(CombinedNode {
            output: Output::of(step),
            level: Arc::new(Level::of(step)?),
            workflow_id: ctx.workflow.id.clone(),
            tools: self.tools.clone(),
        }))
    }

    fn admin_only(&self, step: &Step) -> Option<String> {
        let level = Level::of(step).ok()?;
        level.flatten("").into_iter().find_map(|(path, part)| match &part.kind {
            PartKind::Python(spec) => spec.admin_only().map(|why| format!("part '{path}': {why}")),
            _ => None,
        })
    }

    async fn check_references(&self, step: &Step, ctx: &BuildContext<'_>) -> Result<Vec<String>> {
        let mut problems = Vec::new();
        let level = Level::of(step)?;
        for (path, part) in level.flatten("") {
            let place = format!("combined_datasource step '{}' part '{path}'", step.id);
            problems.extend(self.check_part(&place, part, &ctx.workflow.id).await?);
        }
        Ok(problems)
    }
}

struct CombinedNode {
    output: Output,
    level: Arc<Level>,
    workflow_id: String,
    tools: Tools,
}

#[async_trait]
impl Node for CombinedNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        let trace_key = format!("_combined_{}", self.output.step);
        let pipeline = Pipeline {
            tools: &self.tools,
            step_id: &self.output.step,
            run_id: &ctx.run_id,
            workflow_id: &self.workflow_id,
            state: &ctx.state,
        };
        let (result, parts) = pipeline.run(&self.level).await;
        let trace = json!({ "parts": parts, "output_part": self.level.output });
        match result {
            Ok(output) => {
                let mut update = self.output.update(output);
                update.insert(trace_key, trace);
                Ok(NodeOutcome::Done(update))
            }
            Err(failure) => {
                let message = failure.to_string();
                let mut update = self.output.update(json!({ "error": message, "part": failure.path }));
                update.insert(trace_key, trace);
                update.insert("error".into(), format!("[step '{}'] {message}", self.output.step).into());
                let error =
                    if failure.error.is_transient() { Error::Unavailable(message) } else { Error::Invalid(message) };
                self.output.failed_with(&ctx, error, update)
            }
        }
    }
}
