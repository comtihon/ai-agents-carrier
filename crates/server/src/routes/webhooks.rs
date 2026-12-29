//! `http` triggers: `POST /webhooks/{workflow}`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::Json;
use axum::RequestExt;
use carrier_core::ports::{RunStarter, StartRun};
use carrier_core::{json, Error, Object, Value};
use carrier_net::mask::masker;
use carrier_steps::triggers::{HttpAuthMode, HttpTriggerConfig, TRIGGER_PAYLOAD};

use crate::app::Services;
use crate::http::{header_text, read_body, Admitted, ApiError, Param, Proof, Routes};

pub fn routes() -> Routes {
    Routes::default().open(Method::POST, "/webhooks/{id}", receive)
}

/// The check the trigger step asks for.
fn authenticate(app: &Services, trigger: &HttpTriggerConfig, headers: &HeaderMap, body: &[u8]) -> Result<Proof, Error> {
    let filled = |text: Option<&str>| text.filter(|text| !text.is_empty()).map(str::to_owned);
    let token = filled(trigger.bearer_token.as_deref());
    let secret = filled(trigger.webhook_secret.as_deref())
        .or_else(|| filled(app.settings.app.webhook_secret.as_ref().map(|secret| secret.expose())));
    let bearer = || Proof::key(token.as_deref()?, header_text(headers, header::AUTHORIZATION.as_str()));
    let hmac = || Proof::hmac_sha256(secret.as_deref()?, body, header_text(headers, trigger.signature_header()));
    let (proof, configured, setup, refusal) = match trigger.auth_mode {
        HttpAuthMode::Bearer => (
            bearer(),
            token.is_some(),
            "Bearer token not configured on the http trigger step",
            "Invalid or missing Bearer token",
        ),
        HttpAuthMode::Hmac => (
            hmac(),
            secret.is_some(),
            "Webhook secret not configured (set WEBHOOK_SECRET or per-workflow webhook_secret)",
            "Invalid or missing webhook signature",
        ),
        HttpAuthMode::Any => (
            bearer().or_else(hmac),
            token.is_some() || secret.is_some(),
            "Neither a bearer token nor a webhook secret is configured on the http trigger step",
            "Invalid or missing Bearer token or webhook signature",
        ),
    };
    if !configured {
        return Err(Error::Unavailable(setup.into()));
    }
    proof.ok_or_else(|| Error::Forbidden(refusal.into()))
}

async fn receive(app: Arc<Services>, mut request: Request) -> Result<Admitted, ApiError> {
    let Param(id) = request.extract_parts::<Param<String>>().await?;
    let headers = request.headers().clone();
    let body: Bytes = read_body(request).await?;
    let workflow = app.stored_workflows.get(&id).await?;
    let workflow = workflow.ok_or_else(|| Error::NotFound(format!("Workflow '{id}' not found")))?;
    // Without an `http` step the deployment's secret still opens the webhook.
    let trigger = match workflow.steps.iter().find(|step| step.kind == "http") {
        Some(step) => HttpTriggerConfig::of(step).map_err(|error| {
            // The reason may quote the setting that is wrong, and that may be
            // the token. Nobody has proved anything yet.
            tracing::error!(
                workflow = id,
                step = step.id,
                error = masker().mask_text(&error.to_string()),
                "unusable http trigger"
            );
            Error::Unavailable(format!("The http trigger step '{}' is not configured correctly", step.id))
        })?,
        None => serde_json::from_value(json!({})).map_err(Error::internal)?,
    };
    let proof = authenticate(&app, &trigger, &headers, &body).inspect_err(|error| {
        tracing::warn!(workflow = id, %error, "webhook refused");
    })?;

    let payload: Value =
        serde_json::from_slice(&body).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&body) }));
    let user_request = match payload.get("request") {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(other) if !other.is_string() && carrier_expr::truthy(other) => carrier_expr::python_str(other),
        _ => payload.to_string(),
    };
    let state = Object::from_iter([(TRIGGER_PAYLOAD.to_owned(), payload)]);
    let start = StartRun { workflow_id: id.clone(), user_request, state, ..StartRun::default() };
    let run_id = app.runs.start(start).await?;
    let reply = json!({ "run_id": run_id, "workflow_id": id, "status": "running" });
    Ok(proof.admit((StatusCode::ACCEPTED, Json(reply))))
}
