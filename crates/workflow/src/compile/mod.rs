//! A workflow definition becomes a graph the engine can execute.

mod reducer;
mod router;
mod step_node;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::WorkflowDefinition;
use carrier_core::step::{BuildContext, RetryDef, Step, StepType};
use carrier_core::{Error, Object, Result};
use carrier_expr::{Condition, Missing};
use carrier_graph::{Edges, Graph, JoinPolicy, NodeKind, NodeSpec, RetryPolicy, Target};

pub use reducer::StateReducer;
pub(crate) use step_node::{ending_rejection, StepNode, REJECTED};

use crate::control;
use crate::definition::normalize::{next_of, normalized, targets_of};
use crate::outputs::StepOutputs;
use crate::registry::StepRegistry;
use crate::trace::Tracer;
use router::RouteRouter;

/// How often a step may run in one run unless it says otherwise.
const DEFAULT_MAX_LOOPS: u32 = 10;

/// Turns definitions into graphs. Compiling is also validating: whatever
/// compiles can be started.
#[derive(Clone)]
pub struct Compiler {
    registry: Arc<StepRegistry>,
    outputs: Option<Arc<StepOutputs>>,
    tracer: Tracer,
}

impl Compiler {
    /// Without `outputs` every step output stays in state.
    pub fn new(registry: Arc<StepRegistry>, outputs: Option<Arc<StepOutputs>>) -> Self {
        Self { registry, outputs, tracer: Tracer::default() }
    }

    /// Where the steps it compiles note their calls.
    pub(crate) fn tracer(&self) -> &Tracer {
        &self.tracer
    }

    pub fn registry(&self) -> &StepRegistry {
        &self.registry
    }

    /// The graph of `workflow`. Errors name the step and what is wrong with it.
    pub fn compile(&self, workflow: &WorkflowDefinition) -> Result<Graph> {
        let steps = normalized(&workflow.steps);
        let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        let mut specs = Vec::with_capacity(steps.len());
        for (index, step) in steps.iter().enumerate() {
            let following = steps.get(index + 1).map(|s| s.id.as_str());
            specs.push(self.node_spec(workflow, step, &ids, following)?);
        }
        join_where_edges_meet(&steps, &mut specs);
        let nodes = steps.iter().zip(specs);
        nodes
            .fold(Graph::builder(), |builder, (step, spec)| builder.node(step.id.clone(), spec))
            .build(steps.first().map(|s| s.id.as_str()))
            .map_err(|e| Error::Invalid(format!("workflow '{}': {e}", workflow.id)))
    }

    /// What is wrong with each step on its own, as `(step id, problem)`; one
    /// broken step does not hide the next.
    pub(crate) fn step_problems(&self, workflow: &WorkflowDefinition) -> Vec<(String, Error)> {
        let steps = normalized(&workflow.steps);
        let ids: HashSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
        let check = |(index, step): (usize, &Step)| {
            let following = steps.get(index + 1).map(|s| s.id.as_str());
            Some((step.id.clone(), self.node_spec(workflow, step, &ids, following).err()?))
        };
        steps.iter().enumerate().filter_map(check).collect()
    }

    fn node_spec(
        &self,
        workflow: &WorkflowDefinition,
        step: &Step,
        ids: &HashSet<&str>,
        following: Option<&str>,
    ) -> Result<NodeSpec> {
        let step_type = self.registry.resolve(&workflow.id, step)?;
        let traits = step_type.traits();
        let max_loops = (!traits.uncounted && !traits.trigger).then(|| step.max_loops.unwrap_or(DEFAULT_MAX_LOOPS));
        Ok(NodeSpec {
            node: Arc::new(self.step_node(workflow, step, step_type)?.at_most(max_loops)),
            kind: control::node_kind(step)?,
            edges: self.edges(&workflow.id, step, step_type, ids, following)?,
            // The engine counts before `when` is looked at; the step node
            // counts only visits that do something.
            max_visits: None,
            grants_visits: step.config.get("restart_loops") == Some(&true.into()),
            retry: step.retry.as_ref().map_or(RetryPolicy::NONE, retry_policy),
        })
    }

    /// `step` wrapped with everything steps have in common.
    pub(crate) fn step_node(
        &self,
        workflow: &WorkflowDefinition,
        step: &Step,
        step_type: &Arc<dyn StepType>,
    ) -> Result<StepNode> {
        let inner = step_type.build(step, &BuildContext { workflow })?;
        let implicit = step_type.implicit_reads(step, workflow);
        Ok(StepNode::new(step, inner, implicit, self.outputs.clone(), self.tracer.clone()))
    }

    fn edges(
        &self,
        workflow_id: &str,
        step: &Step,
        step_type: &Arc<dyn StepType>,
        ids: &HashSet<&str>,
        following: Option<&str>,
    ) -> Result<Edges> {
        let target = |id: Option<&str>| match id.filter(|id| ids.contains(id)) {
            Some(id) => Target::Node(id.to_owned()),
            None => Target::End,
        };
        if control::is_fan_out(&step.kind) {
            return Ok(Edges::FanOut(targets_of(step).into_iter().map(|id| target(Some(id))).collect()));
        }
        let routes = step.routes.as_deref().unwrap_or_default();
        if control::node_kind(step)? == NodeKind::FirstWins {
            // It has one way on whatever its routes say, and a wrong one means
            // the following step.
            let declared = next_of(step).or_else(|| routes.first()?.next.as_deref());
            return Ok(Edges::To(target(declared.filter(|id| ids.contains(id)).or(following))));
        }
        if routes.is_empty() {
            return Ok(Edges::To(target(next_of(step))));
        }
        if routes.len() > 1 && !step_type.traits().multi_route {
            return Err(Error::Invalid(format!(
                "Step '{}' (type={}) cannot have more than 1 route; only switch, langgraph-agent, claude-agent, \
                 human_approval and dynamic support multiple routes.",
                step.id, step.kind
            )));
        }
        let targets: Vec<Target> = routes.iter().map(|r| target(r.next.as_deref())).collect();
        let router = RouteRouter::new(workflow_id, step, routes, targets.clone(), self.outputs.clone())?;
        Ok(match router.unconditional() {
            Some(only) => Edges::To(only),
            None => Edges::Conditional { router: Arc::new(router), targets },
        })
    }
}

/// Parallel branches that lead to the same ordinary step run it once, after
/// all of them arrived. Without branches a join lets everything through, so
/// loops and alternative routes are unaffected.
fn join_where_edges_meet(steps: &[Step], specs: &mut [NodeSpec]) {
    let mut incoming: HashMap<String, usize> = HashMap::new();
    for spec in specs.iter() {
        let targets = match &spec.edges {
            Edges::To(target) => std::slice::from_ref(target),
            Edges::FanOut(targets) | Edges::Conditional { targets, .. } => targets,
        };
        for target in targets {
            if let Target::Node(id) = target {
                *incoming.entry(id.clone()).or_default() += 1;
            }
        }
    }
    for (step, spec) in steps.iter().zip(specs) {
        if spec.kind == NodeKind::Task && incoming.get(&step.id).is_some_and(|edges| *edges > 1) {
            spec.kind = NodeKind::Join(JoinPolicy::AllSucceed);
        }
    }
}

/// Whether `condition` holds. One that cannot be evaluated is logged, since it
/// otherwise looks like one that is false.
pub(crate) fn holds(condition: &Condition, state: &Object, missing: Missing, workflow_id: &str, step_id: &str) -> bool {
    condition.try_eval(state, missing).unwrap_or_else(|error| {
        tracing::warn!(workflow = workflow_id, step = step_id, %error, "a condition could not be evaluated");
        condition.eval(state, missing)
    })
}

fn retry_policy(retry: &RetryDef) -> RetryPolicy {
    RetryPolicy {
        max_attempts: retry.max_attempts.max(1),
        initial: Duration::from_secs(retry.initial_seconds),
        max: Duration::from_secs(retry.max_seconds.max(retry.initial_seconds)),
    }
}
