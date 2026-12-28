use carrier_core::model::WorkflowDefinition;
use carrier_core::step::Step;
use carrier_core::Value;
use serde::Serialize;

use super::normalize::{declared_edges, implicit_edges, normalized, Edge};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphNode {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
}

/// The `/graph` response: what runs, with the edges nobody wrote down apart.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GraphView {
    pub id: String,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub implicit_edges: Vec<GraphEdge>,
}

fn node(step: &Step) -> GraphNode {
    let name = step.config.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&step.id);
    GraphNode { id: step.id.clone(), kind: step.kind.clone(), name: name.to_owned() }
}

pub fn graph_view(workflow: &WorkflowDefinition) -> GraphView {
    let edge = |(source, target): Edge| GraphEdge { source, target };
    GraphView {
        id: workflow.id.clone(),
        nodes: workflow.steps.iter().map(node).collect(),
        edges: declared_edges(&normalized(&workflow.steps)).into_iter().map(edge).collect(),
        implicit_edges: implicit_edges(&workflow.steps).into_iter().map(edge).collect(),
    }
}
