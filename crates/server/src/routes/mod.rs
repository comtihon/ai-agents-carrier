//! Every built-in route, one file per area. Handlers parse, authorise, call a
//! service and map the result; decisions belong to the services.

mod agent_body;
mod agents;
pub(crate) mod approvals;
mod datasources;
mod grants;
mod health;
mod llm;
pub(crate) mod managed;
pub(crate) mod mcp;
mod people;
mod run_data;
mod run_view;
mod runs;
mod scripts;
mod setups;
mod webhooks;
mod workflows;

pub(crate) use grants::Presenter;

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
        scripts::routes(),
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
