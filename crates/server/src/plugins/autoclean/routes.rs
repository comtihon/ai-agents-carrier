//! For super admins only, which [`Autoclean`] checks.

use std::sync::Arc;

use axum::extract::Extension;
use axum::http::StatusCode;
use carrier_core::{json, Value};

use super::records::{Kind, Trashed};
use super::{Autoclean, AutocleanSettings};
use crate::http::{ApiResult, Json, Param, Params, Routes, User};
use crate::routes::answer;

type State = Extension<Arc<Autoclean>>;

pub(super) fn all(autoclean: &Arc<Autoclean>, api: &str) -> Routes {
    Routes::default()
        .get("/autoclean", overview)
        .get("/autoclean/settings", settings)
        .put("/autoclean/settings", save_settings)
        .post("/autoclean/preview", preview)
        .get("/autoclean/log", log)
        .get("/autoclean/trash", trash)
        .post("/autoclean/trash/{id}/restore", restore)
        .get("/autoclean/pins", pins)
        .put("/autoclean/pins/{kind}/{id}", pin)
        .delete("/autoclean/pins/{kind}/{id}", unpin)
        .under(api)
        .provide(Arc::clone(autoclean))
}

async fn overview(User(caller): User, Extension(autoclean): State) -> ApiResult {
    answer(autoclean.overview(&caller).await?)
}

async fn settings(User(caller): User, Extension(autoclean): State) -> ApiResult {
    answer(autoclean.settings(&caller).await?)
}

async fn save_settings(
    User(caller): User,
    Extension(autoclean): State,
    Json(body): Json<AutocleanSettings>,
) -> ApiResult {
    autoclean.save_settings(&caller, &body).await?;
    answer(body)
}

/// Deletes nothing.
async fn preview(User(caller): User, Extension(autoclean): State, Json(body): Json<AutocleanSettings>) -> ApiResult {
    answer(autoclean.preview(&caller, &body).await?)
}

async fn log(User(caller): User, Extension(autoclean): State, params: Params) -> ApiResult {
    let limit = params.number("limit", 50, 1..=500)?;
    answer(json!({ "entries": autoclean.log(&caller, usize::try_from(limit).unwrap_or(500)).await? }))
}

async fn trash(User(caller): User, Extension(autoclean): State) -> ApiResult {
    // Without the definitions themselves.
    let shown = |entry: Trashed| -> Value {
        json!({
            "id": entry.id, "kind": entry.kind, "item_id": entry.item_id, "name": entry.name,
            "reason": entry.reason, "deleted_at": entry.deleted_at, "expires_at": entry.expires_at,
        })
    };
    let items: Vec<Value> = autoclean.trashed(&caller).await?.into_iter().map(shown).collect();
    answer(json!({ "items": items }))
}

async fn restore(User(caller): User, Extension(autoclean): State, Param(id): Param<String>) -> ApiResult {
    let entry = autoclean.restore(&caller, &id).await?;
    answer(json!({ "kind": entry.kind, "id": entry.item_id }))
}

async fn pins(User(caller): User, Extension(autoclean): State) -> ApiResult {
    let pins = autoclean.pins(&caller).await?;
    let shown = pins.iter().map(|pin| json!({ "kind": pin.kind, "id": pin.item_id, "by": pin.by, "at": pin.at }));
    answer(json!({ "pins": shown.collect::<Vec<_>>() }))
}

async fn pin(
    User(caller): User,
    Extension(autoclean): State,
    Param((kind, id)): Param<(Kind, String)>,
) -> ApiResult<StatusCode> {
    autoclean.pin(&caller, kind, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn unpin(
    User(caller): User,
    Extension(autoclean): State,
    Param((kind, id)): Param<(Kind, String)>,
) -> ApiResult<StatusCode> {
    autoclean.unpin(&caller, kind, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
