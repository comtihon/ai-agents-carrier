//! Carrier's own users and teams: works with any identity provider.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use carrier_core::model::{ApprovalLevel, Document, Subject, TeamRole};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::cache::ExpiringMap;

/// Someone who has used carrier. Membership is stored here rather than on the
/// team, so nobody can be in two teams.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct User {
    /// `sub` of their tokens.
    #[serde(rename = "id")]
    pub sub: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub team_role: Option<TeamRole>,
    #[serde(default)]
    pub last_seen: Option<DateTime<Utc>>,
    /// Roles and super-admin status of the last recorded request. For display:
    /// what a request may do comes from its own token.
    #[serde(default)]
    pub roles: Option<Vec<String>>,
    #[serde(default)]
    pub is_super_admin: Option<bool>,
    /// Which approvals they may answer; not stored until somebody chose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<ApprovalLevel>,
    /// Changes with every write, so that two writers cannot undo each other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

impl User {
    /// Their team and role in it.
    pub fn membership(&self) -> Option<(&str, TeamRole)> {
        let team = self.team_id.as_deref().filter(|t| !t.is_empty())?;
        Some((team, self.team_role.unwrap_or(TeamRole::Member)))
    }

    /// As they were last seen; only the team is that of now.
    fn into_subject(self) -> Subject {
        Subject {
            team: self.membership().map(|(team, role)| (team.to_owned(), role)),
            approvals: self.approvals.unwrap_or_default(),
            is_super_admin: self.is_super_admin.unwrap_or_default(),
            roles: self.roles.unwrap_or_default().into_iter().collect(),
            id: self.sub,
            name: self.name,
            email: self.email,
        }
    }

    /// For sorting and display.
    pub(crate) fn label(&self) -> &str {
        let filled = |text: &'_ Option<String>| text.as_ref().is_some_and(|t| !t.is_empty());
        if filled(&self.name) {
            self.name.as_deref().unwrap_or_default()
        } else if filled(&self.email) {
            self.email.as_deref().unwrap_or_default()
        } else {
            &self.sub
        }
    }
}

impl Document for User {
    const COLLECTION: &'static str = "users";
    const KIND: &'static str = "user";

    fn id(&self) -> &str {
        &self.sub
    }
}

/// A team. Names are unique.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    pub name: String,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

impl Document for Team {
    const COLLECTION: &'static str = "teams";
    const KIND: &'static str = "team";

    fn id(&self) -> &str {
        &self.id
    }
}

/// Team names by id.
pub type TeamNames = Arc<HashMap<String, String>>;

/// A caller is recorded at most this often; membership is read every time.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
const NAMES_TTL: Duration = Duration::from_secs(30);
const WRITE_ATTEMPTS: usize = 10;

/// Reads and writes users and teams. Who may do so is decided in
/// [`crate::teams`].
pub struct Directory {
    users: Arc<dyn Repository<User>>,
    teams: Arc<dyn Repository<Team>>,
    touched: ExpiringMap<String, (BTreeSet<String>, bool)>,
    names: std::sync::RwLock<Option<(TeamNames, Instant)>>,
}

impl Directory {
    pub fn new(users: Arc<dyn Repository<User>>, teams: Arc<dyn Repository<Team>>) -> Self {
        Self { users, teams, touched: ExpiringMap::new(50_000), names: std::sync::RwLock::default() }
    }

    pub async fn user(&self, sub: &str) -> Result<Option<User>> {
        self.users.get(sub).await
    }

    /// Sorted by display name.
    pub async fn users(&self) -> Result<Vec<User>> {
        let mut users = self.users.list().await?;
        users.sort_by_cached_key(|u| u.label().to_lowercase());
        Ok(users)
    }

    pub async fn members(&self, team_id: &str) -> Result<Vec<User>> {
        let mut filter = Object::new();
        filter.insert("team_id".into(), team_id.into());
        let mut users = self.users.find(filter).await?;
        users.sort_by_cached_key(|u| u.label().to_lowercase());
        Ok(users)
    }

    /// The team `sub` is in now.
    pub async fn team_of(&self, sub: &str) -> Result<Option<String>> {
        Ok(self.user(sub).await?.and_then(|u| u.membership().map(|(team, _)| team.to_owned())))
    }

    /// Change one user, creating them if needed, without losing a change made
    /// at the same time.
    async fn change(&self, sub: &str, change: impl Fn(&mut User) + Send + Sync) -> Result<User> {
        for _ in 0..WRITE_ATTEMPTS {
            let stored = self.users.get(sub).await?;
            let expected = json!(stored.as_ref().and_then(|u| u.revision));
            let mut user = stored.clone().unwrap_or_else(|| User { sub: sub.to_owned(), ..User::default() });
            change(&mut user);
            user.revision = Some(user.revision.unwrap_or(0) + 1);
            let written = match stored {
                Some(_) => self.users.replace_if(&user, "revision", &expected).await?,
                None => match self.users.insert(&user).await {
                    Ok(()) => true,
                    Err(Error::Conflict(_)) => false,
                    Err(error) => return Err(error),
                },
            };
            if written {
                return Ok(user);
            }
        }
        Err(Error::Unavailable(format!("user '{sub}' is being changed by someone else; try again")))
    }

    /// Record that `subject` made a request, now and then, and at once when
    /// their roles changed.
    pub async fn touch(&self, subject: &Subject) -> Result<()> {
        let access = (subject.roles.clone(), subject.is_super_admin);
        if self.touched.get(&subject.id).is_some_and(|last| last == access) {
            return Ok(());
        }
        self.change(&subject.id, |user| {
            seen(user, subject.name.as_deref(), subject.email.as_deref());
            user.roles = Some(subject.roles.iter().cloned().collect());
            user.is_super_admin = Some(subject.is_super_admin);
        })
        .await?;
        self.touched.insert(subject.id.clone(), access, TOUCH_INTERVAL);
        Ok(())
    }

    /// Store the name and email a login produced. `None` leaves one alone.
    pub async fn record_profile(&self, sub: &str, name: Option<&str>, email: Option<&str>) -> Result<()> {
        self.touched.remove(&sub.to_owned());
        self.change(sub, |user| seen(user, name, email)).await.map(drop)
    }

    /// Put `sub` in a team, or in none.
    pub async fn set_membership(&self, sub: &str, membership: Option<(&str, TeamRole)>) -> Result<User> {
        self.change(sub, |user| {
            user.team_id = membership.map(|(team, _)| team.to_owned());
            user.team_role = membership.map(|(_, role)| role);
        })
        .await
    }

    pub async fn set_approvals(&self, sub: &str, level: ApprovalLevel) -> Result<User> {
        self.change(sub, |user| user.approvals = Some(level)).await
    }

    /// Whether somebody may not answer every approval they see. While nobody
    /// is limited, it does not matter who answers one.
    pub async fn limits_approvals(&self) -> Result<bool> {
        let limited = |user: &User| user.approvals.is_some_and(|level| level != ApprovalLevel::All);
        Ok(self.users.list().await?.iter().any(limited))
    }

    /// The one user with this email, as they were last seen.
    pub async fn by_email(&self, email: &str) -> Result<Option<Subject>> {
        let is_theirs = |user: &User| user.email.as_deref().is_some_and(|own| own.eq_ignore_ascii_case(email.trim()));
        let mut found = self.users.list().await?.into_iter().filter(is_theirs);
        let (Some(user), None) = (found.next(), found.next()) else { return Ok(None) };
        Ok(Some(user.into_subject()))
    }

    /// Somebody who is not here to show a token: in their team of now, with the
    /// roles of their last request. One who is not known has neither.
    pub async fn absent(&self, sub: &str) -> Result<Subject> {
        let user = self.user(sub).await?;
        Ok(user.unwrap_or_else(|| User { sub: sub.to_owned(), ..User::default() }).into_subject())
    }

    /// Forget a user, membership included; whether they were known.
    pub async fn delete_user(&self, sub: &str) -> Result<bool> {
        self.touched.remove(&sub.to_owned());
        self.users.delete(sub).await
    }

    /// Sorted by name.
    pub async fn teams(&self) -> Result<Vec<Team>> {
        let mut teams = self.teams.list().await?;
        teams.sort_by_cached_key(|t| t.name.to_lowercase());
        let names = teams.iter().map(|t| (t.id.clone(), t.name.clone())).collect();
        self.remember(Some(Arc::new(names)));
        Ok(teams)
    }

    pub async fn team(&self, id: &str) -> Result<Option<Team>> {
        self.teams.get(id).await
    }

    /// [`Error::Conflict`] when the name is taken.
    pub async fn create_team(&self, name: &str) -> Result<Team> {
        self.check_name(name, None).await?;
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
        let team = Team { id, name: name.to_owned(), created_at: Utc::now() };
        self.teams.insert(&team).await.map_err(|e| name_conflict(e, name))?;
        self.remember(None);
        Ok(team)
    }

    /// `None` when the team does not exist.
    pub async fn rename_team(&self, id: &str, name: &str) -> Result<Option<Team>> {
        self.check_name(name, Some(id)).await?;
        let Some(mut team) = self.teams.get(id).await? else { return Ok(None) };
        let old = std::mem::replace(&mut team.name, name.to_owned());
        let renamed = self.teams.replace_if(&team, "name", &old.into()).await.map_err(|e| name_conflict(e, name))?;
        self.remember(None);
        Ok(renamed.then_some(team))
    }

    /// Delete a team; its members are in none afterwards.
    pub async fn delete_team(&self, id: &str) -> Result<()> {
        for member in self.members(id).await? {
            self.change(&member.sub, |user| {
                // They may have moved on meanwhile.
                if user.team_id.as_deref() == Some(id) {
                    user.team_id = None;
                    user.team_role = None;
                }
            })
            .await?;
        }
        self.teams.delete(id).await?;
        self.remember(None);
        Ok(())
    }

    async fn check_name(&self, name: &str, own: Option<&str>) -> Result<()> {
        let mut filter = Object::new();
        filter.insert("name".into(), name.into());
        let taken = self.teams.find(filter).await?.iter().any(|t| Some(t.id.as_str()) != own);
        if taken {
            Err(name_taken(name))
        } else {
            Ok(())
        }
    }

    fn remember(&self, names: Option<TeamNames>) {
        let mut known = self.names.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        *known = names.map(|n| (n, Instant::now()));
    }

    /// Names for showing next to a `team_id`; a rename elsewhere shows within
    /// seconds.
    pub async fn team_names(&self) -> Result<TeamNames> {
        let known = |own: &Self| {
            let names = own.names.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            names.as_ref().filter(|(_, at)| at.elapsed() < NAMES_TTL).map(|(n, _)| Arc::clone(n))
        };
        if let Some(names) = known(self) {
            return Ok(names);
        }
        self.teams().await?;
        Ok(known(self).unwrap_or_default())
    }

    /// `subject` with the team they are in now, recorded as seen. When the
    /// directory cannot be read they count as in no team: they see less, never
    /// more.
    pub async fn resolve(&self, mut subject: Subject) -> Subject {
        let user = async {
            self.touch(&subject).await?;
            self.user(&subject.id).await
        };
        match user.await {
            Ok(user) => {
                subject.team = user.as_ref().and_then(User::membership).map(|(t, r)| (t.to_owned(), r));
                subject.approvals = user.and_then(|user| user.approvals).unwrap_or_default();
            }
            Err(error) => {
                tracing::error!(%error, user = %subject.id, "team lookup failed; treating the caller as in no team");
                subject.team = None;
                subject.approvals = ApprovalLevel::None;
            }
        }
        subject
    }

    /// Everything a login script is told about teams, by id.
    pub(crate) async fn team_index(&self) -> Result<BTreeMap<String, Team>> {
        Ok(self.teams().await?.into_iter().map(|t| (t.id.clone(), t)).collect())
    }
}

fn seen(user: &mut User, name: Option<&str>, email: Option<&str>) {
    let filled = |text: Option<&str>| text.filter(|t| !t.is_empty()).map(str::to_owned);
    user.name = filled(name).or(user.name.take());
    user.email = filled(email).or(user.email.take());
    user.last_seen = Some(Utc::now());
}

fn name_taken(name: &str) -> Error {
    Error::Conflict(format!("A team named '{name}' already exists"))
}

/// A creation of the same name that raced with the check.
fn name_conflict(error: Error, name: &str) -> Error {
    if matches!(error, Error::Conflict(_)) {
        name_taken(name)
    } else {
        error
    }
}
