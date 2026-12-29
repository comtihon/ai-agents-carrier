use std::collections::BTreeSet;

use axum::extract::State;
use axum::http::StatusCode;
use carrier_auth::approvals;
use carrier_core::model::{ApprovalLevel, Caller, ResourceKind, Run, RunStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{json, Error, Value};
use carrier_steps::approvals::{ApprovalCase, ApproverScope, CaseFilter, CaseStatus, Reviewer};
use serde::Deserialize;

use super::{answer, wants_summary};
use crate::app::{reviewer, Services};
use crate::http::{ApiError, ApiResult, App, Json, Param, Params, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/approvals", list)
        .get("/approvals/pending/count", pending)
        .get("/approvals/history", history)
        .get("/approvals/{id}", get)
        .post("/approvals/{id}/decide", decide)
        .post("/approvals/{id}/veto", veto)
}

/// Waiting runs that are counted.
const MOST_RUNS: u32 = 200;

const STATUSES: [(&str, CaseStatus); 5] = [
    ("pending", CaseStatus::Pending),
    ("approved", CaseStatus::Approved),
    ("rejected", CaseStatus::Rejected),
    ("expired", CaseStatus::Expired),
    ("cancelled", CaseStatus::Cancelled),
];

fn ensure_enabled(app: &Services) -> Result<(), ApiError> {
    if app.settings.approvals.enabled {
        return Ok(());
    }
    Err(ApiError::status(StatusCode::NOT_IMPLEMENTED, "Approvals backend not configured"))
}

/// The approvals that are the caller's to answer, unless all are.
pub(crate) async fn scope(app: &Services, caller: &Caller) -> carrier_core::Result<Option<ApproverScope>> {
    let level = approvals::level(caller);
    let person = caller.subject().filter(|_| level != ApprovalLevel::None).cloned();
    let workflows = match level {
        ApprovalLevel::All => return Ok(None),
        ApprovalLevel::Team => {
            let mut workflows = app.workflows.list(caller).await?;
            workflows.retain(|workflow| approvals::can_approve(caller, Some(&workflow.ownership), &[]));
            workflows.into_iter().map(|workflow| workflow.id).collect()
        }
        ApprovalLevel::Personal | ApprovalLevel::None => BTreeSet::new(),
    };
    Ok(Some(ApproverScope { workflows, person }))
}

/// A filter without what belongs to workflows and data sources the caller may
/// not see, or is not theirs to answer.
pub(crate) async fn visible(app: &Services, caller: &Caller) -> carrier_core::Result<CaseFilter> {
    Ok(CaseFilter {
        hidden_workflows: app.catalog.hidden_ids(caller, ResourceKind::Workflow).await?,
        hidden_datasources: app.catalog.hidden_ids(caller, ResourceKind::DataSource).await?,
        scope: scope(app, caller).await?,
        ..CaseFilter::default()
    })
}

pub(crate) async fn case_for(app: &Services, caller: &Caller, id: &str) -> carrier_core::Result<ApprovalCase> {
    let missing = || Error::NotFound("Approval case not found".into());
    let case = app.approvals.get(id).await?.ok_or_else(missing)?;
    let owners = [(ResourceKind::Workflow, &case.workflow_id), (ResourceKind::DataSource, &case.datasource_id)];
    for (kind, owner) in owners {
        if !app.catalog.visible(caller, kind, owner).await? {
            return Err(missing());
        }
    }
    if scope(app, caller).await?.is_some_and(|scope| !scope.covers(&case)) {
        return Err(missing());
    }
    Ok(case)
}

fn small(number: u64) -> usize {
    usize::try_from(number).unwrap_or(usize::MAX)
}

fn responses(cases: &[ApprovalCase], summary: bool) -> Vec<Value> {
    cases.iter().map(|case| case.to_response(summary)).collect()
}

async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    ensure_enabled(&app)?;
    let summary = wants_summary(&params)?;
    let limit = params.number("limit", 50, 0..=u64::MAX)?.clamp(1, 200);
    let offset = params.number("offset", 0, 0..=u64::MAX)?;
    let named = |name| params.text(name).filter(|value| !value.is_empty()).map(str::to_owned);
    let filter = CaseFilter {
        status: params.choice("status", &STATUSES)?,
        workflow_id: named("workflow_id"),
        datasource_id: named("datasource_id"),
        run_id: named("run_id"),
        ..visible(&app, &caller).await?
    };
    let (cases, total) = app.approvals.list(&filter, small(limit), small(offset)).await?;
    answer(json!({ "items": responses(&cases, summary), "total": total, "limit": limit, "offset": offset }))
}

/// Runs that wait for a decision of the caller, without those of a case.
async fn waiting_runs(app: &Services, caller: &Caller, of_cases: &BTreeSet<String>) -> carrier_core::Result<usize> {
    if approvals::level(caller) == ApprovalLevel::None {
        return Ok(0);
    }
    let filter = RunFilter {
        exclude_workflow_ids: app.catalog.hidden_ids(caller, ResourceKind::Workflow).await?,
        statuses: vec![RunStatus::WaitingApproval],
        limit: MOST_RUNS,
        ..RunFilter::default()
    };
    let mut waiting = app.run_store.list(&filter).await?.0;
    // The run of a case the caller may not answer is not theirs, either.
    waiting.retain(|run| !of_cases.contains(&run.id));
    let mut count = 0;
    for run in &waiting {
        count += usize::from(may_decide(app, caller, run).await?);
    }
    Ok(count)
}

/// `run` may be a row of a list.
pub(crate) async fn may_decide(app: &Services, caller: &Caller, run: &Run) -> carrier_core::Result<bool> {
    Ok(approvals::level(caller) == ApprovalLevel::All || app.runs.may_decide(caller, run).await?)
}

async fn pending(State(app): App, User(caller): User) -> ApiResult {
    if !app.settings.approvals.enabled {
        return answer(json!({ "count": 0, "runs": waiting_runs(&app, &caller, &BTreeSet::new()).await? }));
    }
    let filter = CaseFilter { status: Some(CaseStatus::Pending), ..visible(&app, &caller).await? };
    let (cases, count) = app.approvals.list(&filter, usize::MAX, 0).await?;
    let of_cases = cases.into_iter().map(|case| case.run_id).collect();
    answer(json!({ "count": count, "runs": waiting_runs(&app, &caller, &of_cases).await? }))
}

async fn history(State(app): App, User(caller): User, params: Params) -> ApiResult {
    ensure_enabled(&app)?;
    let (workflow, source) = (params.required("workflow_id")?, params.required("datasource_id")?);
    let operation = params.required("operation")?;
    let limit = params.number("limit", 25, 0..=u64::MAX)?.clamp(1, 100);
    let summary = wants_summary(&params)?;
    for (kind, id) in [(ResourceKind::Workflow, workflow), (ResourceKind::DataSource, source)] {
        if !app.catalog.visible(&caller, kind, id).await? {
            return Err(Error::NotFound("Approval history not found".into()).into());
        }
    }
    let mut history = app.approvals.history(workflow, source, operation, small(limit)).await?;
    if let Some(scope) = scope(&app, &caller).await? {
        history.cases.retain(|case| scope.covers(case));
        // The streak counts them all.
        if history.cases.is_empty() && !scope.workflows.contains(workflow) {
            return Err(Error::NotFound("Approval history not found".into()).into());
        }
    }
    answer(json!({
        "history_key": history.key,
        "items": responses(&history.cases, summary),
        "streak": history.streak,
        "streak_decision": history.streak_decision,
        "threshold": history.threshold,
        "autonomous_next": history.streak >= history.threshold,
    }))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    ensure_enabled(&app)?;
    answer(case_for(&app, &caller, &id).await?.to_response(false))
}

/// A name a request gives for whoever is behind it. Only a service may give
/// one; a signed-in user is who their token says.
fn on_behalf(caller: &Caller, named: Option<String>) -> Option<String> {
    named.filter(|name| !name.is_empty() && caller.subject().is_none())
}

#[derive(Deserialize)]
struct Decision {
    approved: bool,
    #[serde(default)]
    reason: Option<String>,
    /// Who decided, from a service that acts for people. Ignored when a user
    /// signed in: they decide in their own name.
    #[serde(default)]
    decided_by_name: Option<String>,
    #[serde(default)]
    decided_by_id: Option<String>,
}

async fn decide(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<Decision>,
) -> ApiResult {
    ensure_enabled(&app)?;
    case_for(&app, &caller, &id).await?;
    let known = reviewer(&caller);
    let by = Reviewer {
        name: on_behalf(&caller, body.decided_by_name).unwrap_or(known.name),
        id: on_behalf(&caller, body.decided_by_id).unwrap_or(known.id),
        source: known.source,
    };
    let case = app.desk.answer(&id, body.approved, by, body.reason.as_deref().unwrap_or_default()).await?;
    answer(case.to_response(false))
}

#[derive(Deserialize)]
struct Veto {
    #[serde(default)]
    by: Option<String>,
}

async fn veto(State(app): App, User(caller): User, Param(id): Param<String>, body: Option<Json<Veto>>) -> ApiResult {
    ensure_enabled(&app)?;
    let closed = || Error::Conflict("Case is not cancellable — no veto window, or it has closed".into());
    if app.approvals.get(&id).await?.is_none() {
        return Err(closed().into());
    }
    case_for(&app, &caller, &id).await?;
    let by = on_behalf(&caller, body.and_then(|Json(body)| body.by)).unwrap_or(reviewer(&caller).name);
    let case = app.desk.veto(&id, &by).await?.ok_or_else(closed)?;
    answer(case.to_response(false))
}
