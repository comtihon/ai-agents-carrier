//! Managing users and teams.
//!
//! Super admins manage everything. A team admin may add users without a team
//! to their own as members and remove its members; who administers a team is
//! a super admin's decision alone. Nobody else manages users at all.

use std::sync::Arc;

use carrier_core::model::{ApprovalLevel, Caller, TeamRole};
use carrier_core::{Error, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::access::Catalog;
use crate::directory::{Directory, Team, TeamNames, User};
use crate::visibility::require_super_admin;

/// Someone in a team.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemberInfo {
    pub sub: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub role: TeamRole,
}

/// A team and who is in it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TeamInfo {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub members: Vec<MemberInfo>,
}

/// The team of a user.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Membership {
    pub id: String,
    pub name: Option<String>,
    pub role: TeamRole,
}

/// A user as the user administration shows them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserInfo {
    pub sub: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub team: Option<Membership>,
    pub is_super_admin: bool,
    pub roles: Vec<String>,
    pub last_seen: Option<DateTime<Utc>>,
    pub approvals: ApprovalLevel,
    /// `team` once more, flat, which some clients read.
    pub team_id: Option<String>,
    pub team_name: Option<String>,
    pub team_role: Option<TeamRole>,
}

/// `role` of a request; none is a member.
pub fn parse_team_role(role: Option<&str>) -> Result<TeamRole> {
    match role.filter(|r| !r.is_empty()) {
        None | Some("member") => Ok(TeamRole::Member),
        Some("admin") => Ok(TeamRole::Admin),
        Some(role) => Err(Error::Invalid(format!("Unknown role '{role}'; expected one of member, admin"))),
    }
}

/// The user and team administration.
#[derive(Clone)]
pub struct Teams {
    directory: Arc<Directory>,
    /// To find what is still shared with a team.
    catalog: Arc<Catalog>,
}

fn is_super_admin(caller: &Caller) -> bool {
    require_super_admin(caller, "").is_ok()
}

/// The team the caller administers.
fn administers(caller: &Caller) -> Option<&str> {
    let (team, role) = caller.subject()?.team.as_ref()?;
    (*role == TeamRole::Admin).then_some(team)
}

fn require_manager(caller: &Caller, team_id: &str) -> Result<()> {
    if is_super_admin(caller) || administers(caller) == Some(team_id) {
        return Ok(());
    }
    Err(Error::Forbidden("Only a super admin or an admin of this team may manage its members".into()))
}

fn clean_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        Err(Error::Invalid("A team needs a name".into()))
    } else {
        Ok(name)
    }
}

fn no_team(id: &str) -> Error {
    Error::NotFound(format!("Team '{id}' not found"))
}

fn no_user(sub: &str) -> Error {
    Error::NotFound(format!("User '{sub}' not found"))
}

fn user_info(user: User, names: &TeamNames) -> UserInfo {
    let team = user.membership().map(|(id, role)| Membership { id: id.to_owned(), name: names.get(id).cloned(), role });
    UserInfo {
        team_name: team.as_ref().and_then(|t| t.name.clone()),
        team,
        is_super_admin: user.is_super_admin.unwrap_or(false),
        roles: {
            let mut roles = user.roles.unwrap_or_default();
            roles.sort_unstable();
            roles
        },
        last_seen: user.last_seen,
        approvals: user.approvals.unwrap_or_default(),
        team_id: user.team_id,
        team_role: user.team_role,
        sub: user.sub,
        name: user.name,
        email: user.email,
    }
}

impl Teams {
    pub fn new(directory: Arc<Directory>, catalog: Arc<Catalog>) -> Self {
        Self { directory, catalog }
    }

    async fn info(&self, team: Team) -> Result<TeamInfo> {
        let members = self.directory.members(&team.id).await?.into_iter().map(|user| MemberInfo {
            role: user.team_role.unwrap_or(TeamRole::Member),
            sub: user.sub,
            name: user.name,
            email: user.email,
        });
        Ok(TeamInfo { members: members.collect(), id: team.id, name: team.name, created_at: team.created_at })
    }

    async fn team(&self, id: &str) -> Result<Team> {
        self.directory.team(id).await?.ok_or_else(|| no_team(id))
    }

    /// Every team for a super admin, else the caller's own.
    pub async fn list(&self, caller: &Caller) -> Result<Vec<TeamInfo>> {
        let mut teams = self.directory.teams().await?;
        if !is_super_admin(caller) {
            let own = caller.subject().and_then(|s| s.team.as_ref()).map(|(team, _)| team);
            teams.retain(|t| Some(&t.id) == own);
        }
        let mut infos = Vec::with_capacity(teams.len());
        for team in teams {
            infos.push(self.info(team).await?);
        }
        Ok(infos)
    }

    pub async fn create(&self, caller: &Caller, name: &str) -> Result<TeamInfo> {
        require_super_admin(caller, "create teams")?;
        self.info(self.directory.create_team(clean_name(name)?).await?).await
    }

    pub async fn rename(&self, caller: &Caller, id: &str, name: &str) -> Result<TeamInfo> {
        require_super_admin(caller, "rename teams")?;
        let team = self.directory.rename_team(id, clean_name(name)?).await?;
        self.info(team.ok_or_else(|| no_team(id))?).await
    }

    /// Refused while any definition is shared with the team.
    pub async fn delete(&self, caller: &Caller, id: &str) -> Result<()> {
        require_super_admin(caller, "delete teams")?;
        self.team(id).await?;
        let shared = self.catalog.shared_with_team(id).await?;
        if shared > 0 {
            return Err(Error::Conflict(format!(
                "Team '{id}' still has {shared} resource(s) shared with it; change their visibility or delete them \
                 first"
            )));
        }
        self.directory.delete_team(id).await
    }

    /// Add someone to a team, or change their role in it.
    pub async fn set_member(&self, caller: &Caller, id: &str, sub: &str, role: Option<&str>) -> Result<TeamInfo> {
        require_manager(caller, id)?;
        let team = self.team(id).await?;
        let role = parse_team_role(role)?;
        if !is_super_admin(caller) {
            let user = self.directory.user(sub).await?;
            match user.as_ref().and_then(User::membership) {
                Some((current, _)) if current != id => {
                    return Err(Error::Conflict(
                        "User is in another team; only a super admin can move users between teams".into(),
                    ));
                }
                _ if role == TeamRole::Admin => {
                    return Err(Error::Forbidden("Only a super admin may make someone a team admin".into()));
                }
                Some((_, TeamRole::Admin)) => {
                    return Err(Error::Forbidden("Only a super admin may change a team admin's role".into()));
                }
                _ => {}
            }
        }
        self.directory.set_membership(sub, Some((id, role))).await?;
        self.info(team).await
    }

    pub async fn remove_member(&self, caller: &Caller, id: &str, sub: &str) -> Result<TeamInfo> {
        require_manager(caller, id)?;
        let team = self.team(id).await?;
        let user = self.directory.user(sub).await?;
        let role = user.as_ref().and_then(User::membership).filter(|(current, _)| *current == id).map(|(_, r)| r);
        match role {
            None => return Err(Error::NotFound(format!("User '{sub}' is not a member of team '{id}'"))),
            Some(TeamRole::Admin) if !is_super_admin(caller) => {
                return Err(Error::Forbidden("Only a super admin may remove a team admin".into()));
            }
            Some(_) => {}
        }
        self.directory.set_membership(sub, None).await?;
        self.info(team).await
    }

    /// Everyone for a super admin; whom they can add or manage for a team
    /// admin.
    pub async fn users(&self, caller: &Caller) -> Result<Vec<UserInfo>> {
        let mut users = self.directory.users().await?;
        if !is_super_admin(caller) {
            let own = administers(caller);
            let own =
                own.ok_or_else(|| Error::Forbidden("Only a super admin or a team admin may list users".into()))?;
            users.retain(|u| u.membership().is_none_or(|(team, _)| team == own));
        }
        let names = self.directory.team_names().await?;
        Ok(users.into_iter().map(|u| user_info(u, &names)).collect())
    }

    /// Put a user in a team with a role, or in none. A login script that
    /// assigns teams does so again on their next login.
    pub async fn set_user_team(
        &self,
        caller: &Caller,
        sub: &str,
        team_id: Option<&str>,
        role: Option<&str>,
    ) -> Result<UserInfo> {
        require_super_admin(caller, "change a user's team")?;
        self.directory.user(sub).await?.ok_or_else(|| no_user(sub))?;
        let membership = match team_id.filter(|t| !t.is_empty()) {
            Some(id) => {
                self.team(id).await?;
                Some((id, parse_team_role(role)?))
            }
            None => None,
        };
        let user = self.directory.set_membership(sub, membership).await?;
        Ok(user_info(user, &self.directory.team_names().await?))
    }

    /// Decide which approvals a user may answer.
    pub async fn set_approvals(&self, caller: &Caller, sub: &str, level: ApprovalLevel) -> Result<UserInfo> {
        require_super_admin(caller, "decide who approves what")?;
        self.directory.user(sub).await?.ok_or_else(|| no_user(sub))?;
        let user = self.directory.set_approvals(sub, level).await?;
        Ok(user_info(user, &self.directory.team_names().await?))
    }

    /// Forget a user. What they own keeps its owner; when they return they are
    /// recorded anew, in no team.
    pub async fn delete_user(&self, caller: &Caller, sub: &str) -> Result<()> {
        require_super_admin(caller, "delete users")?;
        if self.directory.delete_user(sub).await? {
            Ok(())
        } else {
            Err(no_user(sub))
        }
    }
}

#[cfg(test)]
#[path = "teams_tests.rs"]
mod tests;
