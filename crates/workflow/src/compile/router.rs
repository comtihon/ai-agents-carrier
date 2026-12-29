use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::step::{RouteDef, Step};
use carrier_core::{Error, Result, Value};
use carrier_expr::{Condition, Missing};
use carrier_graph::{NodeError, Route, Router, State, Target};

use super::holds;
use crate::outputs::{Reads, StepOutputs};

/// Longest delay a route may ask for.
const MAX_WAIT: Duration = Duration::from_secs(3600);

enum Guard {
    /// `when: null`: the default route.
    Always,
    /// A blank condition matches nothing.
    Never,
    If(Condition),
}

struct ParsedRoute {
    guard: Guard,
    when: Option<String>,
    target: Target,
    delay: Option<Duration>,
}

/// Picks the first route whose condition holds.
pub(super) struct RouteRouter {
    workflow_id: String,
    step_id: String,
    routes: Vec<ParsedRoute>,
    /// Keys the conditions read; stored outputs behind them are resolved.
    reads: Reads,
    outputs: Option<Arc<StepOutputs>>,
}

impl RouteRouter {
    /// `targets` are the resolved destinations of `routes`, in order.
    pub(super) fn new(
        workflow_id: &str,
        step: &Step,
        routes: &[RouteDef],
        targets: Vec<Target>,
        outputs: Option<Arc<StepOutputs>>,
    ) -> Result<Self> {
        let mut reads = std::collections::BTreeSet::new();
        let mut parsed = Vec::with_capacity(routes.len());
        for (route, target) in routes.iter().zip(targets) {
            let guard = match route.when.as_deref() {
                None => Guard::Always,
                Some(when) if when.trim().is_empty() => Guard::Never,
                Some(when) => {
                    let condition =
                        Condition::parse(when).map_err(|e| Error::Invalid(format!("step '{}': {e}", step.id)))?;
                    reads.extend(condition.names());
                    Guard::If(condition)
                }
            };
            let delay = route.wait_seconds.as_ref().and_then(delay_of);
            parsed.push(ParsedRoute { guard, when: route.when.clone(), target, delay });
        }
        Ok(Self {
            workflow_id: workflow_id.to_owned(),
            step_id: step.id.clone(),
            routes: parsed,
            reads: Reads::Keys(reads),
            outputs,
        })
    }

    /// The destination when there is nothing to decide and nothing to wait for.
    pub(super) fn unconditional(&self) -> Option<Target> {
        match self.routes.as_slice() {
            [ParsedRoute { guard: Guard::Always, delay: None, target, .. }] => Some(target.clone()),
            _ => None,
        }
    }

    fn no_match(&self) -> NodeError {
        let checked: Vec<&str> = self.routes.iter().map(|r| r.when.as_deref().unwrap_or_default()).collect();
        NodeError::Fatal(format!(
            "router: no route matched on state and no default (when=null) was declared; checked={checked:?}. \
             Add a `when: null` route or a condition that covers this case."
        ))
    }
}

/// Numbers and numeric strings; anything else, and a negative one, is ignored.
fn delay_of(value: &Value) -> Option<Duration> {
    let seconds = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    let delay = seconds.filter(|s: &f64| *s > 0.0)?;
    Some(Duration::try_from_secs_f64(delay).unwrap_or(MAX_WAIT).min(MAX_WAIT))
}

#[async_trait]
impl Router for RouteRouter {
    async fn route(&self, state: &State) -> Result<Route, NodeError> {
        let resolved;
        let state = match &self.outputs {
            Some(outputs) => {
                resolved = outputs.resolve(&self.step_id, state, &self.reads).await?;
                &resolved
            }
            None => state,
        };
        let matches = |route: &&ParsedRoute| match &route.guard {
            Guard::Always => true,
            Guard::Never => false,
            Guard::If(condition) => holds(condition, state, Missing::Fallback, &self.workflow_id, &self.step_id),
        };
        let chosen = self.routes.iter().find(matches).ok_or_else(|| self.no_match())?;
        Ok(Route {
            target: chosen.target.clone(),
            delay: chosen.delay,
            reason: chosen.when.clone().unwrap_or_default(),
        })
    }
}
