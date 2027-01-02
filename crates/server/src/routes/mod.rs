//! Every built-in route, one file per area. Handlers parse, authorise, call a
//! service and map the result; decisions belong to the services.

mod agent_body;
mod agents;
pub(crate) mod approvals;
mod datasources;
mod drafts;
mod grants;
mod health;
mod llm;
pub(crate) mod managed;
pub(crate) mod mcp;
mod people;
mod run_data;
pub(crate) mod run_view;
mod runs;
mod scripts;
mod settings;
mod setups;
mod webhooks;
mod workflows;

pub(crate) use grants::Presenter;

use carrier_auth::visibility::require_super_admin;
use carrier_core::model::Caller;
use carrier_core::{Error, Value};
use serde::Serialize;

use crate::http::{ApiResult, Params, Routes};

/// All of them. `api` is the prefix of the REST API, `/api/v1`.
pub fn all(api: &str) -> Routes {
    let versioned = [
        agents::routes(),
        approvals::routes(),
        datasources::routes(),
        llm::routes(),
        people::routes(),
        run_data::routes(),
        runs::routes(),
        drafts::routes(),
        scripts::routes(),
        settings::routes(),
        setups::routes(),
        webhooks::routes(),
        workflows::routes(),
    ];
    versioned.into_iter().fold(Routes::default(), Routes::merge).under(api).merge(health::routes()).merge(mcp::routes())
}

/// `value` as a JSON response.
pub(crate) fn answer(value: impl Serialize) -> ApiResult {
    Ok(axum::Json(serde_json::to_value(value).map_err(Error::internal)?))
}

/// `?view=summary` leaves out the bulky fields.
pub(crate) fn wants_summary(params: &Params) -> ApiResult<bool> {
    Ok(params.choice("view", &[("full", false), ("summary", true)])?.unwrap_or_default())
}

/// `?include_system=false` leaves out what carrier and its integrations
/// brought along. Only super admins have that choice: nobody else is shown
/// more than before, whatever they send.
pub(crate) fn hides_system(params: &Params, caller: &Caller) -> ApiResult<bool> {
    let include = params.choice("include_system", &[("true", true), ("false", false)])?.unwrap_or(true);
    Ok(!include && require_super_admin(caller, "hide system items").is_ok())
}

/// The fields of `value`, which must serialize to an object.
fn fields(value: impl Serialize) -> carrier_core::Result<carrier_core::Object> {
    match serde_json::to_value(value) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(other) => Err(Error::internal(format!("expected an object, got {other}"))),
        Err(error) => Err(Error::internal(error)),
    }
}

/// Step types under the names clients draw icons for.
fn step_label(kind: &str) -> &str {
    match kind {
        "mcp" => "fetch",
        "human_approval" => "approval",
        "langgraph-agent" | "claude-agent" => "agent",
        other => other,
    }
}
