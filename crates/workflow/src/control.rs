//! Step types that only shape the graph: `parallel`, `join`, `proceed_or`,
//! `switch`. The engine gives them their behaviour; their nodes do nothing.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_core::step::{BuildContext, Step, StepType, StepTypeInfo, Traits};
use carrier_core::Result;
use carrier_graph::{JoinPolicy, Node, NodeContext, NodeError, NodeKind, NodeOutcome};
use serde::Deserialize;

const PARALLEL: &str = "parallel";
const JOIN: &str = "join";
const PROCEED_OR: &str = "proceed_or";
const SWITCH: &str = "switch";

/// Whether a step of this type starts all its `targets` at once.
pub(crate) fn is_fan_out(kind: &str) -> bool {
    kind == PARALLEL
}

/// How the engine schedules `step`.
pub(crate) fn node_kind(step: &Step) -> Result<NodeKind> {
    Ok(match step.kind.as_str() {
        JOIN => NodeKind::Join(match step.parse::<JoinConfig>()?.failure_policy {
            FailurePolicy::And => JoinPolicy::AllSucceed,
            FailurePolicy::Or => JoinPolicy::Tolerant,
        }),
        PROCEED_OR => NodeKind::FirstWins,
        _ => NodeKind::Task,
    })
}

#[derive(Deserialize)]
struct JoinConfig {
    #[serde(default)]
    failure_policy: FailurePolicy,
}

/// What a failed branch does to its `join`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FailurePolicy {
    /// It fails the run.
    #[default]
    And,
    /// The join carries on with the others.
    Or,
}

struct PassThrough;

#[async_trait]
impl Node for PassThrough {
    async fn run(&self, _ctx: NodeContext) -> Result<NodeOutcome, NodeError> {
        Ok(NodeOutcome::done())
    }
}

struct ControlStep {
    name: &'static str,
    label: &'static str,
    multi_route: bool,
}

impl StepType for ControlStep {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: self.name, label: self.label, integration: None, trigger: false }
    }

    fn traits(&self) -> Traits {
        Traits { multi_route: self.multi_route, uncounted: true, ..Traits::default() }
    }

    fn build(&self, _step: &Step, _ctx: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(PassThrough))
    }
}

pub(crate) fn step_types() -> impl Iterator<Item = Arc<dyn StepType>> {
    [
        ControlStep { name: PARALLEL, label: "Parallel", multi_route: false },
        ControlStep { name: JOIN, label: "Join", multi_route: false },
        ControlStep { name: PROCEED_OR, label: "Proceed on first", multi_route: false },
        ControlStep { name: SWITCH, label: "Switch", multi_route: true },
    ]
    .into_iter()
    .map(|step| Arc::new(step) as Arc<dyn StepType>)
}
