use axum::extract::State;
use axum::http::StatusCode;
use carrier_core::model::{Caller, ResourceKind};
use carrier_core::{json, Error, Value};
use carrier_steps::approvals::{ApprovalCase, CaseFilter, CaseStatus, Reviewer};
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

/// A filter without what belongs to workflows and data sources the caller may
/// not see.
pub(crate) async fn visible(app: &Services, caller: &Caller) -> carrier_core::Result<CaseFilter> {
    Ok(CaseFilter {
        hidden_workflows: app.catalog.hidden_ids(caller, ResourceKind::Workflow).await?,
        hidden_datasources: app.catalog.hidden_ids(caller, ResourceKind::DataSource).await?,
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

async fn pending(State(app): App, User(caller): User) -> ApiResult {
    if !app.settings.approvals.enabled {
        return answer(json!({ "count": 0 }));
    }
    let filter = CaseFilter { status: Some(CaseStatus::Pending), ..visible(&app, &caller).await? };
    answer(json!({ "count": app.approvals.list(&filter, 0, 0).await?.1 }))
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
    let history = app.approvals.history(workflow, source, operation, small(limit)).await?;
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

