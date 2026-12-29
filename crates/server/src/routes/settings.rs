//! What super admins set for the whole deployment, one section per area.

use axum::extract::State;
use carrier_core::{json, Object};
use serde::Deserialize;

use super::answer;
use crate::http::{ApiResult, App, Json, Param, Routes, User};

pub fn routes() -> Routes {
    Routes::default().get("/settings", list).get("/settings/{section}", get).put("/settings/{section}", save)
}

async fn list(State(app): App, User(caller): User) -> ApiResult {
    answer(json!({ "sections": app.settings_desk.list(&caller).await? }))
}

async fn get(State(app): App, User(caller): User, Param(section): Param<String>) -> ApiResult {
    answer(app.settings_desk.get(&caller, &section).await?)
}

#[derive(Deserialize)]
struct Change {
    /// A field that is left out stays as it is, `null` is the default.
    value: Object,
    /// The version the change was made on. Left out: whatever is stored.
    #[serde(default)]
    version: Option<u64>,
}

async fn save(
    State(app): App,
    User(caller): User,
    Param(section): Param<String>,
    Json(body): Json<Change>,
) -> ApiResult {
    answer(app.settings_desk.save(&caller, &section, &body.value, body.version).await?)
}
