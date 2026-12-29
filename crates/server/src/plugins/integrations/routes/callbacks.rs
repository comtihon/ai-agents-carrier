//! Approve or reject a waiting run: from a client of the API, or with a link
//! in a message.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Html;
use axum::RequestExt;
use carrier_core::interrupt::Decision;
use carrier_core::model::Caller;
use carrier_core::{json, Error};
use serde::Deserialize;

use crate::app::Services;
use crate::http::{Admitted, ApiError, ApiResult, App, Json, Param, Proof, Routes, User};
use crate::routes::answer;

pub(super) fn routes() -> Routes {
    Routes::default()
        .post("/callbacks/{id}/approve", approve)
        .post("/callbacks/{id}/reject", reject)
        .open(Method::GET, "/callbacks/{id}/approve", |app, request| follow_link(app, request, true))
        .open(Method::GET, "/callbacks/{id}/reject", |app, request| follow_link(app, request, false))
}

fn from_message(reason: Option<String>) -> Decision {
    Decision { reason, approver_source: Some("slack".into()), ..Decision::default() }
}

async fn approve(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    let run = app.runs.approve(&caller, &id, from_message(None)).await?;
    answer(json!({ "run_id": id, "status": run.status }))
}

#[derive(Default, Deserialize)]
struct Rejection {
    #[serde(default)]
    reason: Option<String>,
}

async fn reject(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    body: Option<Json<Rejection>>,
) -> ApiResult {
    let reason = body.and_then(|Json(body)| body.reason);
    let run = app.runs.reject(&caller, &id, from_message(reason)).await?;
    answer(json!({ "run_id": id, "status": run.status }))
}

/// A browser sends no credentials with a link: whoever has it may decide.
async fn follow_link(app: Arc<Services>, mut request: Request, approved: bool) -> Result<Admitted, ApiError> {
    super::opened_by_a_person(&request)?;
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    // It says nothing about who opened it.
    if app.directory.limits_approvals().await? {
        let refusal = "Links like this one no longer decide: not everybody may approve everything here. Sign in to \
                       carrier and answer there.";
        return Err(Error::Forbidden(refusal.into()).into());
    }
    let decided = if approved {
        app.runs.approve(&Caller::System, &id, from_message(None)).await
    } else {
        app.runs.reject(&Caller::System, &id, from_message(None)).await
    };
    let page = match decided {
        Ok(_) if approved => page("Approved", "✅", "The workflow run has been approved and will continue."),
        Ok(_) => page("Rejected", "🚫", "The workflow run has been rejected and will not continue."),
        Err(Error::Conflict(_)) => page("Already actioned", "ℹ️", "This run has already been approved or rejected."),
        Err(error) => return Err(error.into()),
    };
    Ok(Proof::public("the link names the run by an id that cannot be guessed").admit((StatusCode::OK, Html(page))))
}

/// All three texts are carrier's own; nothing here is escaped.
fn page(title: &'static str, emoji: &'static str, body: &'static str) -> String {
    include_str!("decided.html").replace("{title}", title).replace("{emoji}", emoji).replace("{body}", body)
}
