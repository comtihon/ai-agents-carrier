//! `on_finish`: steps that run once when a run is over, whatever its status.
//!
//! They cannot wait for anyone (nothing could resume them), every one runs even
//! when an earlier one failed, and none changes the run's status.

use std::collections::HashSet;
use std::sync::Arc;

use carrier_core::model::{Run, WorkflowDefinition};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_expr::{Condition, Missing};
use carrier_graph::{Node, NodeContext, NodeOutcome, Reducer};
use chrono::{SecondsFormat, Utc};
use tokio_util::sync::CancellationToken;

use crate::compile::{holds, Compiler, StateReducer};
use crate::registry::StepRegistry;

/// State key of the record. Its presence means "done": it is stored before the
/// first step runs, so a crash cannot repeat the clean-up.
pub const RECORD: &str = "_on_finish";
/// State key: a trigger's subject went away (its pull request was closed).
pub const SUBJECT_GONE: &str = "_pr_closed_cancel";

const ERROR_CHARS: usize = 2000;

/// Check ids and types of the `on_finish` steps.
pub fn validate(registry: &StepRegistry, workflow: &WorkflowDefinition) -> Result<()> {
    let mut ids: HashSet<&str> = workflow.steps.iter().map(|s| s.id.as_str()).collect();
    for (i, step) in workflow.on_finish.iter().enumerate() {
        let problem = |what: String| Err(Error::Invalid(format!("workflow '{}': {what}", workflow.id)));
        let id = step.id.trim();
        if id.is_empty() {
            return problem(format!("on_finish[{i}] needs an id"));
        }
        if !ids.insert(id) {
            return problem(format!("on_finish step id '{id}' is used twice (ids are shared with steps)"));
        }
        if !registry.get(&step.kind).is_some_and(|t| t.traits().on_finish) {
            let catalogue = registry.catalogue();
            let allowed = |name: &&str| registry.get(name).is_some_and(|t| t.traits().on_finish);
            let allowed: Vec<&str> = catalogue.iter().map(|t| t.name).filter(allowed).collect();
            let allowed = allowed.join(", ");
            return problem(format!("on_finish step '{id}' has type '{}'; on_finish allows {allowed}", step.kind));
        }
    }
    Ok(())
}

/// One runnable `on_finish` step.
pub(crate) struct FinishStep {
    id: String,
    when: Option<Condition>,
    /// Posts to the run's subject: pointless once that is gone.
    comments: bool,
    node: Arc<dyn Node>,
}

/// Whether the step comments on the pull request that started the run.
fn comments_on_subject(step: &Step, integration: Option<&str>) -> bool {
    integration == Some("github") && step.config.get("operation").and_then(Value::as_str) == Some("comment")
}

pub(crate) fn build(compiler: &Compiler, workflow: &WorkflowDefinition) -> Result<Vec<FinishStep>> {
    workflow.on_finish.iter().map(|step| build_step(compiler, workflow, step)).collect()
}

fn build_step(compiler: &Compiler, workflow: &WorkflowDefinition, step: &Step) -> Result<FinishStep> {
    let step_type = compiler.registry().resolve(&workflow.id, step)?;
    let when = step.when.as_deref().filter(|w| !w.trim().is_empty()).map(Condition::parse).transpose();
    Ok(FinishStep {
        id: step.id.trim().to_owned(),
        when: when.map_err(|e| Error::Invalid(format!("on_finish step '{}': {e}", step.id)))?,
        comments: comments_on_subject(step, step_type.info().integration),
        node: Arc::new(compiler.step_node(workflow, step, step_type)?.unguarded()),
    })
}

/// What keeps `on_finish` steps from running, as `(step id, problem)`.
pub(crate) fn step_problems(compiler: &Compiler, workflow: &WorkflowDefinition) -> Vec<(String, Error)> {
    let check = |step: &Step| Some((step.id.clone(), build_step(compiler, workflow, step).err()?));
    workflow.on_finish.iter().filter_map(check).collect()
}

/// The state the steps see: the run's final state plus how it ended.
pub(crate) fn finish_state(run: &Run, failed_step: Option<&str>) -> Object {
    let mut state = run.state.clone();
    state.shift_remove("__step_error__");
    state.shift_remove("__failed_step__");
    let error = state.get("error").filter(|e| !e.is_null()).map(carrier_expr::python_str).unwrap_or_default();
    state.insert("run_status".into(), json!(run.status));
    state.insert("run_error".into(), error.into());
    state.insert("failed_step".into(), failed_step.unwrap_or_default().into());
    state.insert("run_id".into(), run.id.clone().into());
    state.insert("workflow_id".into(), run.graph_id.clone().into());
    state
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)
}

/// The record stored before the first step runs.
pub(crate) fn begin(run: &Run) -> Value {
    json!({ "status": run.status, "started_at": now(), "steps": {} })
}

/// Run `steps` and return the completed `record`.
pub(crate) async fn execute(run: &Run, steps: Vec<FinishStep>, mut state: Object, mut record: Value) -> Value {
    let mut results = Object::new();
    let subject_gone = state.get(SUBJECT_GONE).is_some_and(carrier_expr::truthy);
    for step in steps {
        let wanted =
            step.when.as_ref().is_none_or(|when| holds(when, &state, Missing::AsNone, &run.graph_id, &step.id));
        if !wanted || (subject_gone && step.comments) {
            results.insert(step.id, json!({ "status": "skipped" }));
            continue;
        }
        let result = match run_step(run, &step, &state).await {
            (update, None) => {
                StateReducer.merge(&mut state, update);
                json!({ "status": "finished" })
            }
            (update, Some(error)) => {
                tracing::warn!(run = %run.id, step = %step.id, %error, "on_finish step failed");
                StateReducer.merge(&mut state, update);
                let error: String = error.chars().take(ERROR_CHARS).collect();
                json!({ "status": "failed", "error": error })
            }
        };
        results.insert(step.id, result);
    }
    record["steps"] = Value::Object(results);
    record["finished_at"] = now().into();
    record
}

/// What the step changed, also on the way to a failure, and why it failed.
async fn run_step(run: &Run, step: &FinishStep, state: &Object) -> (Object, Option<String>) {
    let mut changed = Object::new();
    let mut ctx = NodeContext {
        run_id: run.id.clone(),
        node: step.id.clone(),
        id: 1,
        state: Arc::new(state.clone()),
        visit: 1,
        attempt: 1,
        resume: None,
        scratch: None,
        recovered: false,
        lease: run.epoch,
        cancel: CancellationToken::new(),
    };
    let outcome = loop {
        match step.node.run(ctx.clone()).await {
            // There is no checkpoint to store the time in, so wait here.
            Ok(NodeOutcome::Again { after, update, scratch }) => {
                let mut state = (*ctx.state).clone();
                StateReducer.merge(&mut state, update.clone());
                StateReducer.merge(&mut changed, update);
                ctx.state = Arc::new(state);
                ctx.scratch = Some(scratch);
                tokio::time::sleep(after).await;
            }
            outcome => break outcome,
        }
    };
    let (update, error) = match outcome {
        Ok(NodeOutcome::Done(update)) => (update, None),
        Ok(NodeOutcome::Skipped) => (Object::new(), None),
        Ok(NodeOutcome::Failed { update, error } | NodeOutcome::SoftFailed { update, error }) => (update, Some(error)),
        Ok(NodeOutcome::Suspend { .. } | NodeOutcome::Again { .. }) => {
            (Object::new(), Some("the step waits for something, which on_finish steps cannot".to_owned()))
        }
        Err(error) => (Object::new(), Some(error.to_string())),
    };
    StateReducer.merge(&mut changed, update);
    (changed, error)
}
