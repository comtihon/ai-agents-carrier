//! Makes every edge of a step list explicit.
//!
//! A step without `next`, `routes` or `targets` continues with the following
//! step. That shorthand is resolved once, on save and before compiling, so
//! nothing else depends on array position and the canvas draws what runs.

use std::collections::BTreeSet;

use carrier_core::step::Step;
use carrier_core::{Error, Result, Value};

use crate::control;

/// Written as `next` of a step that ends its branch. Any destination that is
/// not a step id ends the branch; this one says so on purpose.
pub const END_MARKER: &str = "END";

/// A step-to-step edge.
pub type Edge = (String, String);

/// The non-empty `next`.
pub(crate) fn next_of(step: &Step) -> Option<&str> {
    step.next.as_deref().filter(|n| !n.is_empty())
}

pub(crate) fn targets_of(step: &Step) -> Vec<&str> {
    let targets = step.config.get("targets").and_then(Value::as_array);
    targets.into_iter().flatten().filter_map(Value::as_str).collect()
}

fn declares_an_edge(step: &Step) -> bool {
    if control::is_fan_out(&step.kind) {
        return !targets_of(step).is_empty();
    }
    next_of(step).is_some() || step.routes.as_ref().is_some_and(|r| !r.is_empty())
}

/// Write out every implicit fall-through: the following step, or
/// [`END_MARKER`] for the last one. Idempotent; declared edges are untouched.
pub fn normalize_edges(steps: &mut [Step]) {
    for i in 0..steps.len() {
        if declares_an_edge(&steps[i]) {
            continue;
        }
        let next = steps.get(i + 1).map_or(END_MARKER, |s| s.id.as_str()).to_owned();
        let step = &mut steps[i];
        if control::is_fan_out(&step.kind) {
            step.config.insert("targets".into(), Value::from(vec![next]));
        } else {
            step.next = Some(next);
        }
    }
}

pub(crate) fn normalized(steps: &[Step]) -> Vec<Step> {
    let mut steps = steps.to_vec();
    normalize_edges(&mut steps);
    steps
}

/// The step-to-step edges the definition states. Destinations that are not
/// step ids end the branch and are left out.
pub fn declared_edges(steps: &[Step]) -> BTreeSet<Edge> {
    let ids: BTreeSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    let mut edges = BTreeSet::new();
    for step in steps {
        let targets = if control::is_fan_out(&step.kind) {
            targets_of(step)
        } else {
            let routes = step.routes.iter().flatten().filter_map(|r| r.next.as_deref());
            routes.chain(next_of(step)).collect()
        };
        for target in targets.into_iter().filter(|t| ids.contains(t)) {
            edges.insert((step.id.clone(), target.to_owned()));
        }
    }
    edges
}

/// Edges that exist only because of step order; shown to the author, who may
/// not have meant them.
pub fn implicit_edges(steps: &[Step]) -> BTreeSet<Edge> {
    &declared_edges(&normalized(steps)) - &declared_edges(steps)
}

/// Trim step ids and refuse empty or repeated ones.
pub(crate) fn check_ids(workflow_id: &str, steps: &mut [Step]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for (i, step) in steps.iter_mut().enumerate() {
        step.id = step.id.trim().to_owned();
        if step.id.is_empty() {
            return Err(Error::Invalid(format!("workflow '{workflow_id}': step {} needs an id", i + 1)));
        }
        if !seen.insert(step.id.clone()) {
            return Err(Error::Invalid(format!("workflow '{workflow_id}': step id '{}' is used twice", step.id)));
        }
    }
    Ok(())
}
