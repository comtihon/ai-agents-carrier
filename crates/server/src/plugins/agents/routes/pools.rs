//! Runtime pools: machines of several people that share the work.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_agents::model::RuntimePool;
use carrier_agents::pools::RuntimePools;
use carrier_auth::access::ScopeRequest;
use carrier_core::model::{Caller, Visibility};
use carrier_core::{json, Error, Result, Value};
use serde::Deserialize;

use super::{answer, Agents, AgentApi};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Routes, User};
use crate::routes::Presenter;

pub fn routes() -> Routes {
    Routes::default()
        .get("/runtime-pools", list)
        .post("/runtime-pools", create)
        .get("/runtime-pools/{pool_id}", get)
        .put("/runtime-pools/{pool_id}", update)
        .delete("/runtime-pools/{pool_id}", delete)
        .post("/runtime-pools/{pool_id}/members", join)
        .delete("/runtime-pools/{pool_id}/members/{agent_id}", leave)
}

async fn present(app: &Arc<Services>, api: &AgentApi, caller: &Caller, pool: &RuntimePool) -> Result<Value> {
    let mut shown = api.pools.present(pool).await?;
    if let Some(fields) = shown.as_object_mut() {
        fields.extend(Presenter::new(app, caller).await?.ownership(pool)?);
        // Pools are shared by visibility only.
        fields.shift_remove("grants");
    }
    Ok(shown)
}

async fn list(State(app): App, axum::Extension(api): Agents, User(caller): User) -> ApiResult {
    let mut shown = Vec::new();
    for pool in api.scoped_pools.list(&caller).await? {
        shown.push(present(&app, &api, &caller, &pool).await?);
    }
    answer(shown)
}

#[derive(Deserialize)]
struct NewPool {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(flatten)]
    rest: PoolBody,
}

#[derive(Deserialize)]
struct PoolBody {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    visibility: Option<Visibility>,
    #[serde(default)]
    team_id: Option<String>,
}

impl PoolBody {
    fn scope(&self) -> ScopeRequest {
        ScopeRequest { visibility: self.visibility, team_id: self.team_id.clone() }
    }
}

async fn create(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Json(body): Json<NewPool>,
) -> ApiResult<impl IntoResponse> {
    if api.scoped_pools.find(&caller, &body.id).await?.is_some() {
        return Err(Error::Conflict(format!("Runtime pool '{}' already exists", body.id)).into());
    }
    let pool = json!({ "id": body.id, "name": body.name, "description": body.rest.description });
    let pool: RuntimePool = serde_json::from_value(pool).map_err(Error::internal)?;
    let saved = api.scoped_pools.create(&caller, pool, &body.rest.scope()).await?;
    Ok((StatusCode::CREATED, answer(present(&app, &api, &caller, &saved).await?)?))
}

async fn get(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
) -> ApiResult {
    let pool = api.scoped_pools.get(&caller, &id).await?;
    answer(present(&app, &api, &caller, &pool).await?)
}

#[derive(Deserialize)]
struct PoolChange {
    #[serde(default)]
    name: Option<String>,
    #[serde(flatten)]
    rest: PoolBody,
}

async fn update(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<PoolChange>,
) -> ApiResult {
    let change = |mut pool: RuntimePool| {
        let (name, description) = (body.name.clone(), body.rest.description.clone());
        async move {
            RuntimePools::refuse_managed(&pool)?;
            pool.name = name.unwrap_or(pool.name);
            if let Some(description) = description {
                pool.description = Some(description).filter(|text| !text.is_empty());
            }
            Ok(pool)
        }
    };
    let saved = api.scoped_pools.edit(&caller, &id, &body.rest.scope(), change).await?;
    answer(present(&app, &api, &caller, &saved).await?)
}

async fn delete(
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
) -> ApiResult<StatusCode> {
    let pool = api.scoped_pools.get(&caller, &id).await?;
    api.pools.check_deletable(&pool).await?;
    api.scoped_pools.delete(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct MemberBody {
    agent_id: String,
}

async fn join(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<MemberBody>,
) -> ApiResult<impl IntoResponse> {
    let pool = api.pools.join(&caller, &id, &body.agent_id).await?;
    Ok((StatusCode::CREATED, answer(present(&app, &api, &caller, &pool).await?)?))
}

async fn leave(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param((id, agent_id)): Param<(String, String)>,
) -> ApiResult {
    let pool = api.pools.leave(&caller, &id, &agent_id).await?;
    answer(present(&app, &api, &caller, &pool).await?)
}
