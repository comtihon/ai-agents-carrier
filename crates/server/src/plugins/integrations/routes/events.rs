//! Events: Pub/Sub topics a workflow can be triggered by.

use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_integrations::pubsub::{EventChanges, NewEvent};

use super::Integrations;
use crate::http::{ApiResult, Json, Param, Params, Routes};
use crate::routes::{answer, wants_summary};

pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/events", list)
        .post("/events", create)
        .get("/events/{id}", get)
        .put("/events/{id}", update)
        .delete("/events/{id}", delete)
}

async fn list(Extension(parts): Integrations, params: Params) -> ApiResult {
    answer(parts.events.list(wants_summary(&params)?).await?)
}

async fn create(Extension(parts): Integrations, Json(new): Json<NewEvent>) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::CREATED, answer(parts.events.create(new).await?)?))
}

async fn get(Extension(parts): Integrations, Param(id): Param<String>) -> ApiResult {
    answer(parts.events.get(&id).await?)
}

async fn update(
    Extension(parts): Integrations,
    Param(id): Param<String>,
    Json(changes): Json<EventChanges>,
) -> ApiResult {
    answer(parts.events.update(&id, changes).await?)
}

/// Workflows that name it stay as they are; their triggers fail to resolve.
async fn delete(Extension(parts): Integrations, Param(id): Param<String>) -> ApiResult<StatusCode> {
    parts.events.delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}
