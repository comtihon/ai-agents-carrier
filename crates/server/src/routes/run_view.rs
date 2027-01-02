//! A run as the API shows it.

use std::collections::BTreeSet;

use carrier_core::model::{Run, RunStatus, StepStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{json, Object, Result, Value};
use carrier_workflow::outputs::OutputRef;

use super::step_label;
use crate::app::Services;

/// Last progress messages shown of each job of a dynamic step.
const JOB_PROGRESS: usize = 8;

/// Types that only direct the flow: being skipped is nothing to explain.
const PASS_THROUGH: [&str; 4] = ["parallel", "join", "switch", "proceed_or"];

/// Marks in state that a gate was answered with no. For routing only: the
/// decision itself is in `approved` and `approval_history`.
const REJECTED: &str = "_rejected";

/// Not falsy the way clients and stored documents mean it: `""`, `{}` and
/// `null` count as nothing recorded.
fn recorded(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| carrier_expr::truthy(value))
}

/// Path of a stored output's file, relative to the API prefix.
pub fn output_url(run_id: &str, reference: &OutputRef) -> String {
    format!("/runs/{run_id}/outputs/{}", file_name(reference))
}

pub fn file_name(reference: &OutputRef) -> &str {
    reference.key.rsplit('/').next().unwrap_or_default()
}

fn status_reason(step: &Value, status: StepStatus, error: &Value) -> Value {
    match status {
        StepStatus::Failed if carrier_expr::truthy(error) => carrier_expr::python_str(error).into(),
        StepStatus::Failed => "failed (no error was recorded)".into(),
        StepStatus::Skipped => {
            if step["type"].as_str().is_some_and(|kind| PASS_THROUGH.contains(&kind)) {
                return Value::Null;
            }
            match recorded(step.get("when")) {
                Some(when) => format!("skipped: when '{}' was falsy", carrier_expr::python_str(when)).into(),
                None => "skipped: the step returned nothing".into(),
            }
        }
        _ => Value::Null,
    }
}

fn step_view(step: &Value, run: &Run) -> Value {
    let id = step["id"].as_str().unwrap_or_default();
    let nothing = Object::new();
    let output = run.step_outputs.get(id).and_then(Value::as_object).unwrap_or(&nothing);
    let status = run.step_statuses.get(id).copied().unwrap_or(StepStatus::Pending);
    let failed = status == StepStatus::Failed;
    let error = if failed {
        let soft = output.get("__step_error__").filter(|marker| marker["step"] == id).map(|marker| &marker["error"]);
        let of_run = run.state.get("error").filter(|_| run.status == RunStatus::Failed);
        let candidates = [output.get("_meta_llm_rejection"), output.get("error"), soft, of_run];
        candidates.into_iter().find_map(recorded).cloned().unwrap_or_default()
    } else {
        Value::Null
    };
    // The error of a failed step has a field of its own.
    let own =
        |key: &str| ["__", "_combined_", REJECTED].iter().any(|own| key.starts_with(own)) || (failed && key == "error");
    let shown = output.iter().filter(|(key, _)| !own(key));
    let shown: Object = shown.map(|(key, value)| (key.clone(), value.clone())).collect();
    let mut view = json!({
        "id": id,
        "type": step_label(step["type"].as_str().unwrap_or("llm")),
        "name": step.get("name").cloned().unwrap_or_else(|| id.into()),
        "status": status,
        "input": run.step_inputs.get(id),
        "output": if shown.is_empty() && !failed { Value::Null } else { shown.into() },
        "summary": output.get("summary"),
        "error": error,
        "status_reason": status_reason(step, status, &error),
    });
    if let Some(combined) = output.get(&format!("_combined_{id}")).filter(|combined| combined.is_object()) {
        view["parts"] = recorded(combined.get("parts")).cloned().unwrap_or_else(|| json!([]));
        view["output_part"] = combined["output_part"].clone();
    }
    view
}

/// `my-workflow` as `My Workflow`.
fn title(id: &str) -> String {
    let mut words = String::with_capacity(id.len());
    let mut inside = false;
    for c in id.chars().map(|c| if matches!(c, '-' | '_') { ' ' } else { c }) {
        if inside {
            words.extend(c.to_lowercase())
        } else {
            words.extend(c.to_uppercase())
        }
        inside = c.is_alphabetic();
    }
    words
}

/// What the run waits for, as the step that waits rendered it.
/// What a person is shown, and what an answer calls it.
pub(crate) fn interrupt_payload(run: &Run) -> (Value, Option<Value>) {
    if !matches!(run.status, RunStatus::WaitingApproval | RunStatus::WaitingAgent) {
        return (json!({}), None);
    }
    let interrupts = run.step_outputs.get("__interrupt__").and_then(Value::as_array);
    let shown = interrupts.and_then(|all| all.iter().find(|one| one["value"].is_object()));
    shown.map_or_else(|| (json!({}), None), |one| (one["value"].clone(), one.get("request").cloned()))
}

/// `partial` marks a row of a list: inputs, outputs and state were not read.
pub fn run_view(run: &Run, partial: bool) -> Value {
    let snapshot = run.workflow_definition.as_ref().unwrap_or(&Value::Null);
    let name = recorded(snapshot.get("name")).cloned();
    let name = name.unwrap_or_else(|| {
        if snapshot.is_null() { run.graph_id.clone() } else { title(snapshot["id"].as_str().unwrap_or(&run.graph_id)) }
            .into()
    });
    let no_steps = Vec::new();
    let steps = snapshot["steps"].as_array().unwrap_or(&no_steps);
    // In the order of the definition; what it does not know comes last.
    let mut failed: Vec<&str> = steps.iter().filter_map(|step| step["id"].as_str()).collect();
    let known: BTreeSet<&str> = failed.iter().copied().collect();
    failed.extend(run.step_statuses.keys().map(String::as_str).filter(|id| !known.contains(id)));
    failed.retain(|id| run.step_statuses.get(*id) == Some(&StepStatus::Failed));
    // One of an ended run is out of date.
    let pause = run.pause.as_ref().filter(|_| matches!(run.status, RunStatus::Running | RunStatus::WaitingQuota));
    let mut state = run.state.clone();
    state.shift_remove(REJECTED);
    let (payload, request) = interrupt_payload(run);
    let mut view = json!({
        "id": run.id,
        "workflow_id": run.graph_id,
        "workflow_name": name,
        "workflow_integration": snapshot["integration"],
        "workflow_managed_by": snapshot["managed_by"],
        "user_request": run.user_request,
        "status": run.status,
        "outcome": run.outcome(),
        "failed_steps": failed,
        "current_step": run.current_step,
        "steps": steps.iter().map(|step| step_view(step, run)).collect::<Vec<_>>(),
        "approval_status": if run.status == RunStatus::WaitingApproval { "pending" } else { "not_required" },
        "approval_gates": [],
        "plan": null,
        "tool_call_results": [],
        "llm_agent_results": [],
        "action_results": [],
        "execution_results": [],
        "intermediate_outputs": state,
        "interrupt_payload": payload,
        "pending_question": run.state.get("_pending_question"),
        "waiting_transition": run.waiting_transition,
        "pause": pause,
        "pending_reason": pause.map(|pause| &pause.reason),
        "resume_at": pause.map(|pause| pause.resume_at),
        "error": run.state.get("error").filter(|_| run.status == RunStatus::Failed),
        "metadata": {},
        "created_at": run.created_at,
        "updated_at": run.updated_at,
        "partial": partial,
        "kind": run.kind,
        "parent_run_id": run.parent_run_id,
        "dynamic": run.dynamic,
        "dynamic_jobs": {},
    });
    if let Some(request) = request {
        view["approval_request"] = request;
    }
    view
}

/// [`run_view`] with stored outputs read back, as far as the display budget
/// goes, and the jobs of dynamic steps.
pub async fn full_view(app: &Services, run: &Run) -> Result<Value> {
    let mut view = run_view(run, false);
    let mut budget = app.settings.step_outputs.display_max_bytes;
    let link = |reference: &OutputRef| Some(output_url(&run.id, reference));
    // Outputs first: they are what people look at.
    let steps = view["steps"].as_array().map_or(0, Vec::len);
    for part in ["output", "input"] {
        for index in 0..steps {
            let place = &mut view["steps"][index][part];
            if let Value::Object(values) = place.take() {
                *place = app.outputs.for_display(values, &mut budget, &link).await.into();
            }
        }
    }
    if let Value::Object(state) = view["intermediate_outputs"].take() {
        view["intermediate_outputs"] = app.outputs.for_display(state, &mut budget, &link).await.into();
    }
    if !run.dynamic.is_empty() {
        view["dynamic_jobs"] = jobs(app, &run.id).await?.into();
    }
    Ok(view)
}

/// The runs of a dynamic step's job attempts, by run id.
async fn jobs(app: &Services, run_id: &str) -> Result<Object> {
    let filter =
        RunFilter { parent_run_id: Some(run_id.to_owned()), include_jobs: true, limit: 1000, ..RunFilter::default() };
    let mut jobs = Object::new();
    for listed in app.run_store.list(&filter).await?.0 {
        // Lists leave the state out. The run may be gone in between.
        let Some(job) = app.run_store.get(&listed.id).await? else { continue };
        let step = job.current_step.clone().unwrap_or_default();
        let progress = job.state.get(&format!("_agent_progress_{step}")).and_then(Value::as_array);
        let progress = progress.map(|all| &all[all.len().saturating_sub(JOB_PROGRESS)..]).unwrap_or_default();
        let row = json!({
            "status": job.status,
            "job_id": step,
            "pending_question": job.state.get("_pending_question"),
            "progress": progress,
            "error": job.state.get("error"),
            "updated_at": job.updated_at,
        });
        jobs.insert(job.id, row);
    }
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_become_titles() {
        for (id, expected) in [("nightly-report", "Nightly Report"), ("a_B2c", "A B2C"), ("x", "X")] {
            assert_eq!(title(id), expected);
        }
    }

    #[test]
    fn a_step_says_why_it_ended() {
        let mut run = Run::new("r1", "wf", "go");
        run.status = RunStatus::Failed;
        run.state = super::super::fields(json!({ "error": "boom" })).unwrap();
        run.workflow_definition = Some(json!({ "id": "wf", "steps": [
            { "id": "a", "type": "llm", "when": "state.x" }, { "id": "b", "type": "switch" },
            { "id": "c", "type": "mcp" }, { "id": "d", "type": "http_call" }, { "id": "e", "type": "llm" },
        ]}));
        run.step_statuses = [
            ("a", StepStatus::Skipped),
            ("b", StepStatus::Skipped),
            ("c", StepStatus::Failed),
            ("d", StepStatus::Failed),
        ]
        .map(|(id, status)| (id.to_owned(), status))
        .into();
        run.step_outputs = super::super::fields(json!({
            "c": { "__step_error__": { "step": "c", "error": "no route" }, "x": 1 },
            "d": { "error": "from the step", "_meta_llm_rejection": "nicer" },
        }))
        .unwrap();
        let view = run_view(&run, false);
        let reasons: Vec<_> =
            view["steps"].as_array().unwrap().iter().map(|step| step["status_reason"].clone()).collect();
        let expected = json!(["skipped: when 'state.x' was falsy", null, "no route", "nicer", null]);
        assert_eq!(Value::Array(reasons), expected);
        assert_eq!(view["steps"][2]["type"], "fetch");
        assert_eq!(view["steps"][2]["output"], json!({ "x": 1 }));
        assert_eq!(view["steps"][4]["status"], "pending");
        assert_eq!((&view["error"], &view["failed_steps"]), (&json!("boom"), &json!(["c", "d"])));
    }
}
