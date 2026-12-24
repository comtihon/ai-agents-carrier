use axum::extract::State;
use axum::http::StatusCode;
use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, ResourceKind, Run, RunStatus};
use carrier_core::ports::{RunFilter, SecretSource, StartRun};
use carrier_core::{json, Error, Object};
use serde::Deserialize;

use super::answer;
use super::run_view::{full_view, run_view};
use crate::app::{reviewer, Services};
use crate::http::{ApiResult, App, Json, Param, Params, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/workflows/runs", list)
        .post("/workflows/runs", start)
        .get("/workflows/runs/groups", groups)
        .get("/workflows/runs/{id}", get)
        .delete("/workflows/runs/{id}", delete)
        .get("/workflows/runs/{id}/trace", trace)
        .post("/workflows/runs/{id}/approve", approve)
        .post("/workflows/runs/{id}/reject", reject)
        .post("/workflows/runs/{id}/terminate", terminate)
        .post("/workflows/runs/{id}/retry", retry)
        .post("/workflows/runs/{id}/restart-from-step", restart)
}

const STATUSES: [(&str, RunStatus); 8] = [
    ("running", RunStatus::Running),
    ("waiting_approval", RunStatus::WaitingApproval),
    ("waiting_agent", RunStatus::WaitingAgent),
    ("waiting_quota", RunStatus::WaitingQuota),
    ("completed", RunStatus::Completed),
    ("failed", RunStatus::Failed),
    ("cancelled", RunStatus::Cancelled),
    ("rejected", RunStatus::Rejected),
];

fn is_waiting(status: RunStatus) -> bool {
    matches!(status, RunStatus::WaitingApproval | RunStatus::WaitingAgent)
}

/// The part of a run filter lists and groups share. Runs belong to whoever
/// sees their workflow.
async fn visible(app: &Services, caller: &Caller, params: &Params) -> ApiResult<RunFilter> {
    let mut exclude_workflow_ids = params.repeated("exclude_workflow_ids");
    exclude_workflow_ids.extend(app.catalog.hidden_ids(caller, ResourceKind::Workflow).await?);
    let search = params.text("search").filter(|text| !text.is_empty()).map(str::to_owned);
    let offset = params.number("offset", 0, 0..=u64::from(u32::MAX))?;
    let offset = u32::try_from(offset).unwrap_or(u32::MAX);
    Ok(RunFilter { exclude_workflow_ids, search, offset, ..RunFilter::default() })
}

fn limit(params: &Params, default: u64, most: u64) -> ApiResult<u32> {
    Ok(u32::try_from(params.number("limit", default, 1..=most)?).unwrap_or(u32::MAX))
}

async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let mut filter = visible(&app, &caller, &params).await?;
    filter.limit = limit(&params, 50, 1000)?;
    if let Some(workflow) = params.text("workflow_id").filter(|id| !id.is_empty()) {
        if filter.exclude_workflow_ids.iter().any(|hidden| hidden == workflow) {
            return answer(json!({ "runs": [], "total": 0 }));
        }
        filter.workflow_ids = Some(vec![workflow.to_owned()]);
    }
    if let Some(status) = params.text("status").filter(|status| !status.is_empty()) {
        let Some((_, status)) = STATUSES.iter().find(|(name, _)| *name == status) else {
            return answer(json!({ "runs": [], "total": 0 }));
        };
        filter.statuses = vec![*status];
    }
    let (runs, total) = app.run_store.list(&filter).await?;
    let mut rows = Vec::with_capacity(runs.len());
    for run in runs {
        // People act on a waiting run from the list, so its question has to
        // be there. There are never many.
        let whole = if is_waiting(run.status) { app.run_store.get(&run.id).await? } else { None };
        rows.push(match whole {
            Some(whole) => run_view(&whole, !is_waiting(whole.status)),
            None => run_view(&run, true),
        });
    }
    answer(json!({ "runs": rows, "total": total }))
}

async fn groups(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let mut filter = visible(&app, &caller, &params).await?;
    filter.limit = limit(&params, 20, 100)?;
    let (groups, total) = app.run_store.groups(&filter).await?;
    let mut rows = Vec::with_capacity(groups.len());
    for group in groups {
        let count = |statuses: &[RunStatus]| statuses.iter().filter_map(|s| group.counts.get(s)).sum::<u64>();
        let mut latest = run_view(&group.latest, true);
        if is_waiting(group.latest.status) {
            if let Some(whole) = app.run_store.get(&group.latest.id).await? {
                latest["interrupt_payload"] = run_view(&whole, true)["interrupt_payload"].take();
            }
        }
        rows.push(json!({
            "workflow_id": group.workflow_id,
            "workflow_name": latest["workflow_name"],
            "workflow_integration": latest["workflow_integration"],
            "latest": latest,
            "counts": {
                "completed": count(&[RunStatus::Completed]),
                "failed": count(&[RunStatus::Failed]),
                "running": count(&RunStatus::INCOMPLETE),
            },
            "total": group.total,
        }));
    }
    answer(json!({ "groups": rows, "total": total }))
}

#[derive(Deserialize)]
struct StartRequest {
    workflow_id: String,
    user_request: String,
}

async fn start(State(app): App, User(caller): User, Json(body): Json<StartRequest>) -> ApiResult {
    let request =
        StartRun { workflow_id: body.workflow_id, user_request: body.user_request, ..StartRun::default() };
    answer(run_view(&app.runs.start_as(&caller, request).await?, false))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    let run = app.runs.get(&caller, &id).await?;
    answer(full_view(&app, &run).await?)
}

async fn delete(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.runs.delete(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn trace(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    let run = app.runs.get(&caller, &id).await?;
    let step = run.current_step.as_deref().unwrap_or("_unscoped");
    let project = app.secrets.get("LANGCHAIN_PROJECT").await?.unwrap_or_else(|| "default".into());
    let link = |trace: &String| format!("https://smith.langchain.com/projects/{project}/runs/{trace}");
    answer(json!({
        "run_id": run.id,
        "status": run.status,
        "trace_data": run.trace_data,
        "agent_progress": run.state.get(&format!("_agent_progress_{step}")).cloned().unwrap_or_else(|| json!([])),
        "langsmith_run_id": run.langsmith_run_id,
        "langsmith_url": run.langsmith_run_id.as_ref().filter(|id| !id.is_empty()).map(link),
    }))
}

/// A decision made through the API, by whoever the token names.
fn decision(caller: &Caller) -> Decision {
    let by = reviewer(caller);
    let named = |text: String| Some(text).filter(|text| !text.is_empty());
    Decision {
        approver_name: named(by.name),
        approver_id: named(by.id),
        approver_source: Some("ui".into()),
        ..Decision::default()
    }
}

#[derive(Default, Deserialize)]
struct ApproveRequest {
    #[serde(default)]
    corrections: Option<Object>,
}

async fn approve(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    body: Option<Json<ApproveRequest>>,
) -> ApiResult {
    let corrections = body.and_then(|Json(body)| body.corrections).unwrap_or_default();
    let decision = Decision { corrections, ..decision(&caller) };
    shown(app.runs.approve(&caller, &id, decision).await?)
}

#[derive(Default, Deserialize)]
struct RejectRequest {
    #[serde(default)]
    reason: Option<String>,
}

async fn reject(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    body: Option<Json<RejectRequest>>,
) -> ApiResult {
    let reason = body.and_then(|Json(body)| body.reason);
    let decision = Decision { reason, ..decision(&caller) };
    shown(app.runs.reject(&caller, &id, decision).await?)
}

/// The answer to a command: the run as it was when the command was accepted.
fn shown(run: Run) -> ApiResult {
    answer(run_view(&run, false))
}

async fn terminate(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    shown(app.runs.terminate(&caller, &id).await?)
}

async fn retry(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    shown(app.runs.retry(&caller, &id).await?)
}

#[derive(Deserialize)]
struct RestartRequest {
    step_id: String,
}

async fn restart(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<RestartRequest>,
) -> ApiResult {
    if body.step_id.is_empty() {
        return Err(Error::Invalid("step_id must name a step of the workflow".into()).into());
    }
    shown(app.runs.restart_from(&caller, &id, &body.step_id).await?)
}
