//! Who the caller is, teams, users and the login script.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use carrier_auth::approvals::level;
use carrier_core::model::{ApprovalLevel, Permission, TeamRole};
use carrier_core::{json, Object};
use serde::Deserialize;

use super::answer;
use crate::http::{ApiResult, App, Json, Param, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/me", me)
        .get("/teams", list_teams)
        .post("/teams", create_team)
        .put("/teams/{id}", rename_team)
        .delete("/teams/{id}", delete_team)
        .put("/teams/{id}/members/{sub}", set_member)
        .delete("/teams/{id}/members/{sub}", remove_member)
        .get("/users", list_users)
        .put("/users/{sub}/team", set_user_team)
        .put("/users/{sub}/approvals", set_user_approvals)
        .delete("/users/{sub}", delete_user)
        .get("/auth/login-script", login_script)
        .put("/auth/login-script", save_login_script)
        .post("/auth/login-script/test", test_login_script)
}

/// Decides which controls a client offers. `is_admin` is the ADMIN permission,
/// which confers no visibility.
async fn me(State(app): App, User(caller): User) -> ApiResult {
    let subject = caller.subject();
    let team = match subject.and_then(|s| s.team.as_ref()) {
        Some((id, role)) => {
            let names = app.directory.team_names().await?;
            json!({ "id": id, "name": names.get(id), "role": role })
        }
        None => json!(null),
    };
    answer(json!({
        "sub": subject.map(|s| &s.id),
        "name": subject.and_then(|s| s.name.as_ref()),
        "is_admin": subject.is_some() && caller.has(Permission::Admin),
        "is_super_admin": subject.is_some_and(|s| s.is_super_admin),
        "auth_enabled": app.authenticator.enabled(),
        "approvals": level(&caller),
        "team": team,
    }))
}

#[derive(Deserialize)]
struct TeamRequest {
    name: String,
}

#[derive(Deserialize)]
struct MemberRequest {
    #[serde(default = "member")]
    role: TeamRole,
}

#[derive(Deserialize)]
struct UserTeamRequest {
    /// `None`: in no team.
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default = "member")]
    role: TeamRole,
}

fn member() -> TeamRole {
    TeamRole::Member
}

fn role_name(role: TeamRole) -> &'static str {
    match role {
        TeamRole::Member => "member",
        TeamRole::Admin => "admin",
    }
}

async fn list_teams(State(app): App, User(caller): User) -> ApiResult {
    answer(app.teams.list(&caller).await?)
}

async fn create_team(
    State(app): App,
    User(caller): User,
    Json(body): Json<TeamRequest>,
) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::CREATED, answer(app.teams.create(&caller, &body.name).await?)?))
}

async fn rename_team(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<TeamRequest>,
) -> ApiResult {
    answer(app.teams.rename(&caller, &id, &body.name).await?)
}

async fn delete_team(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.teams.delete(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_member(
    State(app): App,
    User(caller): User,
    Param((id, sub)): Param<(String, String)>,
    body: Option<Json<MemberRequest>>,
) -> ApiResult {
    let role = body.map(|Json(body)| role_name(body.role));
    answer(app.teams.set_member(&caller, &id, &sub, role).await?)
}

async fn remove_member(State(app): App, User(caller): User, Param((id, sub)): Param<(String, String)>) -> ApiResult {
    answer(app.teams.remove_member(&caller, &id, &sub).await?)
}

async fn list_users(State(app): App, User(caller): User) -> ApiResult {
    answer(app.teams.users(&caller).await?)
}

async fn set_user_team(
    State(app): App,
    User(caller): User,
    Param(sub): Param<String>,
    Json(body): Json<UserTeamRequest>,
) -> ApiResult {
    let role = Some(role_name(body.role));
    answer(app.teams.set_user_team(&caller, &sub, body.team_id.as_deref(), role).await?)
}

#[derive(Deserialize)]
struct ApprovalsRequest {
    level: ApprovalLevel,
}

async fn set_user_approvals(
    State(app): App,
    User(caller): User,
    Param(sub): Param<String>,
    Json(body): Json<ApprovalsRequest>,
) -> ApiResult {
    answer(app.teams.set_approvals(&caller, &sub, body.level).await?)
}

async fn delete_user(State(app): App, User(caller): User, Param(sub): Param<String>) -> ApiResult<StatusCode> {
    app.teams.delete_user(&caller, &sub).await?;
    app.stars.forget(&sub).await?;
    app.drafts.forget(&sub).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct LoginScriptRequest {
    /// Blank or `None` disables the stored script.
    #[serde(default)]
    script: Option<String>,
}

#[derive(Deserialize)]
struct LoginScriptTest {
    /// `None`: the active script.
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    claims: Object,
    /// A stored user to pass as `ctx.user`.
    #[serde(default)]
    sub: Option<String>,
}

async fn login_script(State(app): App, User(caller): User) -> ApiResult {
    answer(app.login.describe(&caller, app.authenticator.enabled()).await?)
}

async fn save_login_script(State(app): App, User(caller): User, Json(body): Json<LoginScriptRequest>) -> ApiResult {
    answer(app.login.save(&caller, body.script, app.authenticator.enabled()).await?)
}

async fn test_login_script(State(app): App, User(caller): User, Json(body): Json<LoginScriptTest>) -> ApiResult {
    answer(app.login.dry_run(&caller, body.script, &body.claims, body.sub.as_deref()).await?)
}
