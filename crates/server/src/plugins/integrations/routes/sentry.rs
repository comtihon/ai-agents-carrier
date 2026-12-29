use std::sync::Arc;

use axum::extract::{Extension, Request, State};
use axum::http::{Method, StatusCode};
use axum::Json as Body;
use carrier_core::Error;
use carrier_integrations::sentry::{Dispatched, SentrySettingsRequest};

use super::{dependents, seed, super_admin, verified, Delivery, Integrations, Parts};
use crate::app::Services;
use crate::http::{Admitted, ApiError, ApiResult, App, Json, Routes, User};
use crate::plugins::integrations::deployment::public_url;
use crate::routes::answer;

const WEBHOOK: &str = "/sentry/webhook";

pub(super) fn routes() -> Routes {
    Routes::default()
        .get("/integrations/sentry", get)
        .put("/integrations/sentry", save)
        .delete("/integrations/sentry", delete)
        .open(Method::POST, WEBHOOK, receive)
}

async fn describe(app: &Services, parts: &Parts) -> ApiResult {
    answer(parts.sentry.describe(&public_url(&app.settings, WEBHOOK)).await?)
}

async fn get(State(app): App, User(caller): User, Extension(parts): Integrations) -> ApiResult {
    super_admin(&caller)?;
    describe(&app, &parts).await
}

async fn save(
    State(app): App,
    User(caller): User,
    Extension(parts): Integrations,
    Json(update): Json<SentrySettingsRequest>,
) -> ApiResult {
    parts.sentry.save(&update, super_admin(&caller)?.as_deref()).await?;
    seed(&app).await;
    describe(&app, &parts).await
}

async fn delete(User(caller): User, Extension(parts): Integrations) -> ApiResult<StatusCode> {
    super_admin(&caller)?;
    parts.sentry.delete().await?;
    dependents::deleted(&parts, "sentry").await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn receive(_: Arc<Services>, request: Request) -> Result<Admitted, ApiError> {
    let delivery = Delivery::read(request).await?;
    let signature = delivery.header("sentry-hook-signature");
    let proof = verified(delivery.parts.sentry.verify_signature(&delivery.body, signature).await).ok_or_else(|| {
        tracing::warn!("a Sentry webhook was refused: invalid or missing signature");
        Error::Unauthorized("Invalid or missing Sentry-Hook-Signature".into())
    })?;
    let payload = delivery.json(&proof)?;
    let resource = delivery.header("sentry-hook-resource").unwrap_or_default().trim();
    let counts = if resource == "installation" {
        Dispatched::default()
    } else {
        delivery.parts.dispatcher.dispatch(resource, &payload, delivery.header("request-id")).await?
    };
    Ok(proof.admit((StatusCode::ACCEPTED, Body(counts))))
}
