use std::sync::Arc;

use axum::extract::Request;
use axum::http::Method;
use axum::Json;
use carrier_core::json;

use crate::app::{Health, Services};
use crate::http::{Admitted, ApiError, Proof, Routes};

const PROBE: &str = "a probe has no credentials; the answer is a status";

pub fn routes() -> Routes {
    Routes::default()
        .open(Method::GET, "/health", |_, _| async { Ok(Proof::public(PROBE).admit(Json(json!({ "status": "ok" })))) })
        .open(Method::GET, "/ready", ready)
        .open(Method::GET, "/health/brain", |app, _| dependency(app, "brain"))
        .open(Method::GET, "/health/sentry", |app, _| dependency(app, "sentry"))
}

/// Ready once there is a workflow to run. Always 200, as probes and monitors
/// read the body.
async fn ready(app: Arc<Services>, _: Request) -> Result<Admitted, ApiError> {
    let ready = app.stored_workflows.list().await.is_ok_and(|all| !all.is_empty());
    let status = if ready { "ready" } else { "not_ready" };
    Ok(Proof::public(PROBE).admit(Json(json!({ "status": status }))))
}

/// An optional dependency being down must not fail a probe, so this is 200
/// whatever it says.
async fn dependency(app: Arc<Services>, name: &'static str) -> Result<Admitted, ApiError> {
    let health = match app.probes.get(name) {
        Some(probe) => probe.health().await,
        None => Health { status: "not_configured", detail: None },
    };
    Ok(Proof::public(PROBE).admit(Json(health)))
}
