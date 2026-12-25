//! What integrations ship, set up by a selection. The UI and the MCP tools are
//! both clients of these routes; every one of them is for administrators of the
//! integration.

use axum::extract::State;
use carrier_workflow::packs::setups::{Scope, Selection};
use serde::Deserialize;

use super::answer;
use crate::http::{ApiResult, App, Json, Param, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/integrations/{integration}/setups", list)
        .post("/integrations/{integration}/setups", apply)
        .post("/integrations/{integration}/setups/check", check)
        .post("/integrations/{integration}/setups/skip", skip)
}

async fn list(app: App, caller: User, integration: Param<String>) -> ApiResult {
    check(app, caller, integration, Json(Scope::default())).await
}

/// The same with the prerequisites of the chosen targets. Changes nothing.
async fn check(
    State(app): App,
    User(caller): User,
    Param(integration): Param<String>,
    Json(scope): Json<Scope>,
) -> ApiResult {
    answer(app.integrations.setups(&caller, &integration, &scope).await?)
}

async fn apply(
    State(app): App,
    User(caller): User,
    Param(integration): Param<String>,
    Json(selection): Json<Selection>,
) -> ApiResult {
    let applied = app.integrations.apply_setups(&caller, &integration, &selection).await;
    // Also after an error: some of it may be there.
    app.scheduler.workflows_changed();
    answer(applied?)
}

#[derive(Deserialize)]
struct Skip {
    /// `false`: suggest them again.
    #[serde(default = "yes")]
    skipped: bool,
}

fn yes() -> bool {
    true
}

async fn skip(
    State(app): App,
    User(caller): User,
    Param(integration): Param<String>,
    Json(body): Json<Skip>,
) -> ApiResult {
    app.integrations.skip_setups(&caller, &integration, body.skipped).await?;
    answer(carrier_core::json!({"skipped": body.skipped}))
}
