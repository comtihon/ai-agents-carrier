//! Which release of acp-web-proxy the machines run.

use axum::extract::State;
use carrier_agents::runners::Machines;
use carrier_config::settings::ProxyChannel;
use carrier_core::{json, Error};
use chrono::Utc;
use serde::Deserialize;

use super::{answer, Agents};
use crate::http::{ApiResult, App, Json, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/acp/runners/proxy-version", get)
        .put("/acp/runners/proxy-version", set)
        .post("/acp/runners/proxy-release/check", check)
}

async fn get(State(app): App, axum::Extension(api): Agents, User(caller): User) -> ApiResult {
    let runners = api.runners()?;
    let config = &app.settings.runners;
    let mut versions = runners.machines.versions(&caller).await?;
    versions["auto_update"] = json!({
        "enabled": config.proxy_auto_update,
        "channel": if config.proxy_release_channel == ProxyChannel::Staging { "staging" } else { "stable" },
        "check_interval_s": config.proxy_release_check_interval.as_secs(),
        "soak_s": config.proxy_release_soak.as_secs(),
        "last_check": runners.watch.status().await?,
    });
    answer(versions)
}

#[derive(Deserialize)]
struct VersionBody {
    /// A release tag; `None` clears the target.
    #[serde(default, rename = "ref")]
    tag: Option<String>,
    /// The commit the tag names; asked from GitHub when missing.
    #[serde(default)]
    sha: Option<String>,
    /// `None` = every machine without a target of its own.
    #[serde(default)]
    runner_ids: Option<Vec<String>>,
}

async fn set(axum::Extension(api): Agents, User(caller): User, Json(body): Json<VersionBody>) -> ApiResult {
    let machines = &api.runners()?.machines;
    let tag = body.tag.as_deref().filter(|tag| !tag.is_empty());
    answer(machines.set_version(&caller, tag, body.sha.as_deref(), body.runner_ids.as_deref()).await?)
}

async fn check(axum::Extension(api): Agents, User(caller): User) -> ApiResult {
    let runners = api.runners()?;
    Machines::require_admin(&caller, "Checking for a new runner release")?;
    if !runners.watch.policy.enabled {
        return Err(Error::Conflict("Runner auto-update is turned off (PROXY_AUTO_UPDATE_ENABLED)".into()).into());
    }
    answer(runners.watch.check(Utc::now(), true).await?)
}
