use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo};
use carrier_core::{Result, Value};
use carrier_graph::{Node, NodeContext, NodeOutcome};
use serde::Deserialize;

use crate::artifacts::{ArtifactFormat, Capture, DataArtifacts};
use crate::outcome::Outcome;

/// `data`: offers data of the run for download. It only observes: it never
/// changes state and never fails a run.
pub struct Data {
    artifacts: Option<Arc<DataArtifacts>>,
}

impl Data {
    /// `artifacts`: `None` when no data stream store is configured.
    pub fn new(artifacts: Option<Arc<DataArtifacts>>) -> Self {
        Self { artifacts }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Selection {
    name: String,
    path: String,
    format: ArtifactFormat,
}

#[async_trait]
impl StepType for Data {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "data", label: "Data", integration: None, trigger: false }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        let (selections, problems) = selections(step.config.get("selections"));
        Ok(Arc::new(DataNode { selections, problems, artifacts: self.artifacts.clone() }))
    }
}

struct DataNode {
    selections: Vec<Selection>,
    problems: Vec<String>,
    artifacts: Option<Arc<DataArtifacts>>,
}

#[async_trait]
impl Node for DataNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        for problem in &self.problems {
            tracing::warn!(run = ctx.run_id, step = ctx.node, "data: {problem} -- nothing recorded for it");
        }
        let Some(artifacts) = &self.artifacts else {
            tracing::warn!(
                run = ctx.run_id,
                step = ctx.node,
                "data: no data stream store configured, nothing recorded"
            );
            return Ok(NodeOutcome::done());
        };
        let at = Capture { run_id: &ctx.run_id, step_id: &ctx.node, visit: ctx.visit };
        for selection in &self.selections {
            let Some(value) = carrier_expr::lookup(&ctx.state, &selection.path).filter(|v| !v.is_null()) else {
                tracing::warn!(
                    run = ctx.run_id,
                    step = ctx.node,
                    "data: selection '{}' path '{}' resolved to nothing -- skipped",
                    selection.name,
                    selection.path
                );
                continue;
            };
            match artifacts.capture(at, &selection.name, selection.format, value).await {
                Ok(artifact) => tracing::info!(
                    run = ctx.run_id,
                    step = ctx.node,
                    artifact = artifact.id,
                    items = artifact.items,
                    truncated = artifact.truncated,
                    "data: '{}' can be downloaded",
                    selection.name
                ),
                Err(error) => tracing::warn!(
                    run = ctx.run_id, step = ctx.node, %error, "data: selection '{}' not recorded", selection.name
                ),
            }
        }
        Ok(NodeOutcome::done())
    }
}

/// The usable entries, and what is wrong with the others: one typo does not
/// cost the other downloads.
fn selections(declared: Option<&Value>) -> (Vec<Selection>, Vec<String>) {
    let entries = match declared {
        None | Some(Value::Null) => return (Vec::new(), vec!["declares no `selections`".into()]),
        Some(Value::Array(entries)) => entries,
        Some(_) => return (Vec::new(), vec!["`selections` must be a list of {name, from, format} entries".into()]),
    };
    let (mut good, mut problems) = (Vec::<Selection>::new(), Vec::new());
    for (index, entry) in entries.iter().enumerate() {
        let text = |field: &str| entry.get(field).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
        let Some(name) = text("name") else {
            problems.push(format!("selection {index} has no `name`"));
            continue;
        };
        let Some(path) = text("from") else {
            problems.push(format!("selection '{name}' has no `from`"));
            continue;
        };
        let format = text("format").unwrap_or("jsonl").to_lowercase();
        let Ok(format) = ArtifactFormat::deserialize(Value::String(format.clone())) else {
            problems.push(format!("selection '{name}' asks for format '{format}'; supported: jsonl, json, csv"));
            continue;
        };
        if good.iter().any(|earlier| earlier.name == name) {
            problems.push(format!("selection '{name}' is declared more than once"));
            continue;
        }
        good.push(Selection { name: name.into(), path: strip_state_prefix(path).into(), format });
    }
    (good, problems)
}

/// Every selection addresses the run's state, however the path is written.
fn strip_state_prefix(path: &str) -> &str {
    ["state.", "$.state.", "$."].iter().find_map(|prefix| path.strip_prefix(prefix)).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use carrier_core::json;

    #[test]
    fn unusable_selections_are_reported_and_the_others_kept() {
        let declared = json!([
            {"name": "rows", "from": "state.projects"},
            {"name": "sum", "from": "$.state.totals.all", "format": "CSV"},
            {"name": "bad", "from": "x", "format": "parquet"},
            {"from": "x"},
            {"name": "rows", "from": "y"},
            {"name": "nowhere"},
            "text",
        ]);
        let (good, problems) = selections(Some(&declared));
        let kept: Vec<_> = good.iter().map(|s| (s.name.as_str(), s.path.as_str(), s.format)).collect();
        assert_eq!(kept, [("rows", "projects", ArtifactFormat::Jsonl), ("sum", "totals.all", ArtifactFormat::Csv)]);
        let expected = ["parquet", "has no `name`", "declared more than once", "has no `from`", "has no `name`"];
        assert_eq!(problems.len(), expected.len());
        for (problem, part) in problems.iter().zip(expected) {
            assert!(problem.contains(part), "{problem}");
        }
        assert!(selections(None).1[0].contains("no `selections`"));
        assert!(selections(Some(&json!("x"))).1[0].contains("must be a list"));
    }
}
