use std::time::Instant;

use carrier_core::model::{Caller, Permission};
use carrier_core::{Error, Object, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::decision::{LoginDecision, TeamDecision, TeamRef};
use super::script::LoginScript;
use super::service::{effective_roles, login_context, LoginService};
use crate::visibility::require_super_admin;

/// Generous for a role mapping; stops a pasted bundle from being stored.
const MAX_SCRIPT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptSource {
    None,
    /// Set by the deployment and read-only.
    Config,
    /// Stored by a super admin.
    Db,
}

/// The active login script and where it comes from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoginScriptInfo {
    pub source: ScriptSource,
    pub editable: bool,
    pub script: Option<String>,
    pub timeout_ms: u64,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
    /// Scripts run for user tokens only, so not with authentication off.
    pub active: bool,
    pub version: Option<u64>,
}

/// The team a decision leads to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DryRunTeam {
    pub id: Option<String>,
    pub name: Option<String>,
    pub role: carrier_core::model::TeamRole,
}

/// What a decision would mean for the caller.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DryRunResult {
    pub roles: Option<Vec<String>>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub team: Option<DryRunTeam>,
    /// `keep`, `clear`, `assign`, `create` (a login would create the team) or
    /// `unknown_team` (a login would leave the membership alone).
    pub team_action: &'static str,
    pub effective_roles: Vec<String>,
    pub permissions: Vec<Permission>,
    pub is_super_admin: bool,
    pub admitted: bool,
}

/// Outcome of a dry run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DryRun {
    pub ok: bool,
    pub result: Option<DryRunResult>,
    pub error: Option<String>,
    pub duration_ms: f64,
}

fn filled(script: Option<String>) -> Option<String> {
    script.filter(|s| !s.trim().is_empty())
}

/// Managing the script. Super admins only.
impl LoginService {
    /// The active script. `active`: whether users authenticate at all.
    pub async fn describe(&self, caller: &Caller, active: bool) -> Result<LoginScriptInfo> {
        require_super_admin(caller, "read the login script")?;
        let mut info = LoginScriptInfo {
            source: ScriptSource::None,
            editable: self.store.is_some() && !self.is_configured(),
            script: None,
            timeout_ms: u64::try_from(self.config.timeout.as_millis()).unwrap_or(u64::MAX),
            updated_at: None,
            updated_by: None,
            active,
            version: None,
        };
        if self.is_configured() {
            info.source = ScriptSource::Config;
            info.script.clone_from(&self.config.script);
        } else if let Some(stored) = self.stored_script().await? {
            info.updated_at = stored.updated_at;
            info.updated_by = stored.updated_by;
            info.version = Some(stored.version);
            info.script = filled(stored.script);
            if info.script.is_some() {
                info.source = ScriptSource::Db;
            }
        }
        Ok(info)
    }

    async fn stored_script(&self) -> Result<Option<super::StoredLoginScript>> {
        match &self.store {
            Some(store) => store.get().await,
            None => Ok(None),
        }
    }

    /// Store `script` after checking that it loads; `None` or blank disables
    /// the stored one. Other replicas follow within seconds.
    pub async fn save(&self, caller: &Caller, script: Option<String>, active: bool) -> Result<LoginScriptInfo> {
        require_super_admin(caller, "change the login script")?;
        if self.is_configured() {
            return Err(Error::Conflict(
                "The login script is set by the deployment (AUTH_LOGIN_SCRIPT or AUTH_LOGIN_SCRIPT_PATH) and cannot \
                 be changed here"
                    .into(),
            ));
        }
        let Some(store) = &self.store else {
            return Err(Error::Unavailable("No store for the login script is configured".into()));
        };
        let script = filled(script);
        if let Some(source) = &script {
            self.load(source).await?;
        }
        let by = caller.subject().map(|s| s.email.clone().or(s.name.clone()).unwrap_or_else(|| s.id.clone()));
        store.save(script, by).await?;
        self.invalidate().await;
        self.describe(caller, active).await
    }

    async fn load(&self, source: &str) -> Result<LoginScript> {
        if source.len() > MAX_SCRIPT_BYTES {
            return Err(Error::BadRequest(format!("The script is larger than {} KiB", MAX_SCRIPT_BYTES / 1024)));
        }
        LoginScript::load(source, self.config.timeout, "login script").await
    }

    /// What `script` (else the active one) would decide for `claims`, with the
    /// real teams and the stored user `sub`. Changes nothing.
    pub async fn dry_run(
        &self,
        caller: &Caller,
        script: Option<String>,
        claims: &Object,
        sub: Option<&str>,
    ) -> Result<DryRun> {
        require_super_admin(caller, "test the login script")?;
        let started = Instant::now();
        let outcome = match self.try_script(filled(script), claims, sub).await {
            Ok(result) => Ok(result),
            Err(Error::BadRequest(why)) => Err(why),
            Err(error) => return Err(error),
        };
        let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(match outcome {
            Ok(result) => DryRun { ok: true, result: Some(result), error: None, duration_ms },
            Err(error) => DryRun { ok: false, result: None, error: Some(error), duration_ms },
        })
    }

    async fn try_script(&self, script: Option<String>, claims: &Object, sub: Option<&str>) -> Result<DryRunResult> {
        let active = match script {
            Some(script) => Some(script),
            None if self.is_configured() => self.config.script.clone(),
            None => filled(self.stored_script().await?.and_then(|s| s.script)),
        };
        let source = active.ok_or_else(|| Error::BadRequest("No login script is active; pass one to test".into()))?;
        let script = self.load(&source).await?;
        let (user, teams) = self.context(sub).await;
        let decision = script.run(&login_context(claims, user.as_ref(), &teams)).await.map_err(Error::BadRequest)?;

        let find = |reference: &TeamRef| match reference {
            TeamRef::Id(id) => teams.get(id),
            TeamRef::Name(name) => teams.values().find(|t| t.name == *name),
        };
        let (team_action, team) = match &decision.team {
            TeamDecision::Keep => ("keep", None),
            TeamDecision::Clear => ("clear", None),
            TeamDecision::Assign(reference, role) => {
                let (action, id, name) = match (find(reference), reference) {
                    (Some(team), _) => ("assign", Some(team.id.clone()), Some(team.name.clone())),
                    (None, TeamRef::Id(id)) => ("unknown_team", Some(id.clone()), None),
                    (None, TeamRef::Name(name)) => ("create", None, Some(name.clone())),
                };
                (action, Some(DryRunTeam { id, name, role: *role }))
            }
        };
        let roles = effective_roles(&self.policy, claims, Some(&decision));
        let verdict = self.policy.evaluate(&roles);
        let LoginDecision { roles: own, name, email, .. } = decision;
        Ok(DryRunResult {
            roles: own.map(|r| r.into_iter().collect()),
            name,
            email,
            team,
            team_action,
            effective_roles: roles.into_iter().collect(),
            is_super_admin: verdict.strict.contains(&Permission::SuperAdmin),
            admitted: verdict.permissions.contains(&Permission::Access),
            permissions: verdict.strict.into_iter().collect(),
        })
    }
}
