//! Sharing and what depends on the caller, for every kind of definition.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_auth::access::{CallerFields, GrantRequest, Scoped};
use carrier_auth::directory::TeamNames;
use carrier_auth::visibility::{granted, team_of};
use carrier_core::model::{Caller, GranteeType, Owned};
use carrier_core::{json, Object, Result};

use super::{answer, fields};
use crate::app::Services;
use crate::http::{ApiResult, App, Json, Param, Routes, User};

/// The definitions of type `T` among the services.
pub type Definitions<T> = fn(&Services) -> &Scoped<T>;

/// The grant routes below `path`, e.g. `/agents`.
pub fn routes<T: Owned>(path: &str, of: Definitions<T>) -> Routes {
    let list = move |State(app): App, User(caller): User, Param(id): Param<String>| async move {
        answer(of(&app).grants(&caller, &id).await?)
    };
    let candidates = move |State(app): App, User(caller): User, Param(id): Param<String>| async move {
        answer(of(&app).grant_candidates(&caller, &id).await?)
    };
    let grant = move |State(app): App, User(caller): User, Param(id): Param<String>, Json(body): Json<GrantRequest>| async move {
        let grant = of(&app).grant(&caller, &id, &body).await?;
        ApiResult::Ok((StatusCode::CREATED, answer(grant)?).into_response())
    };
    let revoke = move |State(app): App, User(caller): User, Param((id, grant)): Param<(String, String)>| async move {
        of(&app).revoke(&caller, &id, &grant).await?;
        ApiResult::Ok(StatusCode::NO_CONTENT)
    };
    Routes::default()
        .get(&format!("{path}/{{id}}/grants"), list)
        .get(&format!("{path}/{{id}}/grants/candidates"), candidates)
        .post(&format!("{path}/{{id}}/grants"), grant)
        .delete(&format!("{path}/{{id}}/grants/{{grant_id}}"), revoke)
}

/// Adds to responses what depends on who asks.
pub struct Presenter {
    caller: Caller,
    teams: TeamNames,
}

impl Presenter {
    pub async fn new(app: &Arc<Services>, caller: &Caller) -> Result<Self> {
        Ok(Self { caller: caller.clone(), teams: app.directory.team_names().await? })
    }

    /// Owner, visibility and what the caller may do: the fields of a list entry.
    pub fn ownership<T: Owned>(&self, item: &T) -> Result<Object> {
        let own = item.ownership();
        let mut entry = Object::new();
        entry.insert("visibility".into(), json!(own.visibility));
        entry.insert("owner_id".into(), json!(own.owner_id));
        entry.insert("owner_name".into(), json!(own.owner_name));
        entry.insert("team_id".into(), json!(team_of(own)));
        entry.extend(fields(CallerFields::of(&self.caller, item.standing(), &self.teams))?);
        Ok(entry)
    }

    /// Every field of `item` and those of [`Self::ownership`]. Grants are
    /// there for whoever may change them.
    pub fn whole<T: Owned>(&self, item: &T) -> Result<Object> {
        let mut entry = fields(item)?;
        entry.extend(self.ownership(item)?);
        if entry.get("can_share") != Some(&json!(true)) {
            entry.shift_remove("grants");
        }
        Ok(entry)
    }
}

/// Mark an entry with the access a grant gives the workflow being edited.
pub fn mark_granted<T: Owned>(entry: &mut Object, item: &T, workflow_id: Option<&str>) {
    let access = workflow_id.and_then(|id| granted(item.ownership(), GranteeType::Workflow, id));
    if let Some(access) = access {
        entry.insert("granted_to_workflow".into(), json!(access));
    }
}
