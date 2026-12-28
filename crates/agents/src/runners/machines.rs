//! What people do with connected machines.
//!
//! Listing, sharing and access to a single machine go through the scoped
//! repositories of the authorization layer; here is what is particular to
//! machines.

use std::collections::BTreeMap;
use std::sync::Arc;

use carrier_core::model::{
    AgentDefinition, AgentProtocol, Caller, Owned, Ownership, Permission, RuntimeKind, Visibility as Shared,
};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Result, Value};
use chrono::Utc;

use super::{AuthenticatedRunner, ProxyUpdates, RunnerHub};
use crate::concurrency::{merge_limits, runner_limits};
use crate::model::{edit, ProxyRef, Runner};
use crate::ports::Visibility;
use crate::text::clip;

/// A change of a machine's settings; `None` leaves one as it is.
#[derive(Debug, Clone, Default)]
pub struct RunnerChange {
    pub name: Option<String>,
    /// Merged into the stored limits; 0 or `None` removes one.
    pub agent_concurrency: Option<BTreeMap<String, Option<u32>>>,
    pub proxy_auto_update: Option<bool>,
}

/// See the module documentation.
pub struct Machines {
    hub: Arc<RunnerHub>,
    updates: Arc<ProxyUpdates>,
    agents: Arc<dyn Repository<AgentDefinition>>,
    visibility: Arc<dyn Visibility>,
    /// Roles that may connect a machine; `*`: whoever may write. Empty:
    /// administrators.
    enroll_roles: Vec<String>,
}

fn is_admin(caller: &Caller) -> bool {
    caller.has(Permission::Admin) || caller.subject().is_some_and(|s| s.is_super_admin)
}

fn slug(text: &str) -> String {
    let mut slug = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = clip(slug.trim_end_matches('-'), 48);
    if slug.is_empty() {
        "runner".into()
    } else {
        slug.to_owned()
    }
}

impl Machines {
    pub fn new(
        hub: Arc<RunnerHub>,
        updates: Arc<ProxyUpdates>,
        agents: Arc<dyn Repository<AgentDefinition>>,
        visibility: Arc<dyn Visibility>,
        enroll_roles: Vec<String>,
    ) -> Self {
        Self { hub, updates, agents, visibility, enroll_roles }
    }

    /// Whether `caller` may look up, approve and deny enrollments.
    pub fn require_enroller(&self, caller: &Caller) -> Result<()> {
        caller.require(Permission::Write)?;
        if self.enroll_roles.is_empty() {
            return if is_admin(caller) {
                Ok(())
            } else {
                Err(Error::Forbidden("Connecting a machine needs admin permission".into()))
            };
        }
        let listed = |role: &String| self.enroll_roles.contains(role);
        let allowed = self.enroll_roles.iter().any(|r| r == "*")
            || caller.subject().is_none_or(|s| s.is_super_admin || s.roles.iter().any(listed));
        if allowed {
            Ok(())
        } else {
            Err(Error::Forbidden("You may not connect machines to carrier".into()))
        }
    }

    /// Who owns and sees a machine `caller` connects.
    pub fn ownership(caller: &Caller, visibility: Shared, team_id: Option<&str>) -> Result<Ownership> {
        let subject = caller.subject();
        let team_id = match (visibility, subject) {
            (Shared::Team, Some(subject)) => {
                let own = subject.team.as_ref().map(|(id, _)| id.as_str());
                let team = team_id.or(own).ok_or_else(|| Error::BadRequest("You are not in a team".into()))?;
                if Some(team) != own && !subject.is_super_admin {
                    return Err(Error::Forbidden("You may only share with your own team".into()));
                }
                Some(team.to_owned())
            }
            (Shared::Team, None) => team_id.map(str::to_owned),
            _ => None,
        };
        Ok(Ownership {
            visibility,
            owner_id: subject.map(|s| s.id.clone()),
            owner_name: subject.and_then(|s| s.name.clone().or_else(|| s.email.clone())),
            team_id,
            grants: Vec::new(),
        })
    }

    /// A machine the caller can see.
    pub async fn get(&self, caller: &Caller, id: &str) -> Result<Runner> {
        let runner = self.hub.runners.get(id).await?;
        let visible = runner.filter(|r| self.visibility.can_see(caller, r.standing()));
        visible.ok_or_else(|| Error::NotFound(format!("Runner '{id}' not found")))
    }

    /// Machines the caller can see, by name.
    pub async fn list(&self, caller: &Caller) -> Result<Vec<Runner>> {
        let mut runners = self.hub.runners.list().await?;
        runners.retain(|r| self.visibility.can_see(caller, r.standing()));
        runners.sort_by_key(|r| (if r.name.is_empty() { &r.id } else { &r.name }).to_lowercase());
        Ok(runners)
    }

    /// A machine as the API shows it. The fields that depend on the caller's
    /// rights (`can_edit`, `team_name`) are added by the server.
    pub async fn present(&self, caller: &Caller, runner: &Runner) -> Result<Value> {
        let now = Utc::now();
        let mut data = json!(runner);
        if let Some(fields) = data.as_object_mut() {
            for hidden in ["secret_hash", "connected_to"] {
                fields.remove(hidden);
            }
        }
        let limits = runner.limits.iter().filter(|(agent, _)| runner.active_limit(agent, now).is_some());
        data["limits"] = json!(limits.collect::<BTreeMap<_, _>>());
        data["agent_auth"] = json!(runner.logins());
        let online = self.hub.is_online(&runner.id).await?;
        data["online"] = json!(online);
        data["proxy"] = ProxyUpdates::summary(runner, self.updates.default_release().await?.as_ref());
        let agents = self.agents.list().await?;
        let slots = runner_limits(runner, &agents);
        let (mut availability, mut quota) = (BTreeMap::new(), BTreeMap::new());
        for agent in &runner.agents {
            let limit = slots.get(agent).copied();
            availability.insert(agent, self.hub.availability(runner, agent, online, limit).await?);
            quota.insert(agent, runner.current_quota(agent, now));
        }
        data["availability"] = json!(availability);
        data["quota"] = json!(quota);
        let mine = agents.iter().filter(|a| a.runner_id.as_ref() == Some(&runner.id));
        let shown = mine.filter(|a| self.visibility.can_see(caller, a.standing()));
        data["agent_definitions"] =
            shown.map(|a| json!({ "id": a.id, "name": a.name, "acp_agent": a.acp_agent })).collect();
        Ok(data)
    }

    /// Change a machine's settings.
    pub async fn change(&self, caller: &Caller, id: &str, change: &RunnerChange) -> Result<Runner> {
        let runner = self.get(caller, id).await?;
        let standing = runner.standing();
        let can_edit = self.visibility.can_edit(caller, standing);
        let name = change.name.as_deref().map(|n| clip(n.trim(), 80).to_owned()).filter(|n| *n != runner.name);
        if name.is_some() && !can_edit {
            return Err(Error::Forbidden("You may not rename this runner".into()));
        }
        let limits =
            change.agent_concurrency.as_ref().map(|c| merge_limits(&runner.agent_concurrency, c)).transpose()?;
        let limits = limits.filter(|l| *l != runner.agent_concurrency);
        if limits.is_some() && !can_edit {
            return Err(Error::Forbidden("You may not change this runner's concurrency limits".into()));
        }
        let follow = change.proxy_auto_update.filter(|f| *f != runner.proxy_auto_update);
        if follow.is_some() && !self.visibility.can_manage(caller, standing) {
            return Err(Error::Forbidden("Only the runner's owner may change how it updates".into()));
        }
        if name.is_some() || limits.is_some() {
            Self::refuse_managed(&runner)?;
        }
        let apply = |stored: &mut Runner| {
            if let Some(name) = &name {
                stored.name.clone_from(name);
            }
            if let Some(limits) = &limits {
                stored.agent_concurrency.clone_from(limits);
            }
            if let Some(follow) = follow {
                stored.proxy_auto_update = follow;
            }
            name.is_some() || limits.is_some() || follow.is_some()
        };
        let changed = edit(&*self.hub.runners, id, apply).await?;
        if follow == Some(true) {
            // Catch up with the default.
            let (updates, id) = (Arc::clone(&self.updates), id.to_owned());
            tokio::spawn(async move { updates.ask_connected(&id).await });
        }
        changed.ok_or_else(|| Error::NotFound(format!("Runner '{id}' not found")))
    }

    /// Name, visibility and limits of a machine from a repository change in git.
    pub fn refuse_managed(runner: &Runner) -> Result<()> {
        match &runner.source {
            Some(source) => Err(Error::Forbidden(format!(
                "Runner '{}' is managed by repository '{}': change its name, visibility and limits in git",
                runner.name, source.repo_name
            ))),
            None => Ok(()),
        }
    }

    /// Disconnect a machine for good.
    pub async fn revoke(&self, caller: &Caller, id: &str) -> Result<()> {
        let runner = self.get(caller, id).await?;
        if !self.visibility.can_manage(caller, runner.standing()) {
            return Err(Error::Forbidden("Only the runner's owner may disconnect it".into()));
        }
        self.remove(id).await
    }

    /// A machine disconnects itself.
    pub async fn disconnect(&self, runner: &AuthenticatedRunner) -> Result<()> {
        self.remove(&runner.id).await
    }

    async fn remove(&self, id: &str) -> Result<()> {
        self.hub.runners.delete(id).await?;
        self.hub.revoke(id);
        tracing::info!(runner = id, "runner revoked");
        Ok(())
    }

    /// An agent definition for an ACP agent of the machine, seen by whom the
    /// machine is seen by; the server creates it as the caller. Without `id`
    /// a free one is chosen.
    pub async fn agent_for(
        &self,
        runner: &Runner,
        acp_agent: &str,
        id: Option<&str>,
        name: Option<&str>,
    ) -> Result<AgentDefinition> {
        if !runner.agents.iter().any(|a| a == acp_agent) {
            let why = format!("Runner '{}' does not offer agent '{acp_agent}'", runner.name);
            return Err(Error::BadRequest(why));
        }
        // An id taken by someone's private agent is taken all the same.
        let id = match id {
            Some(id) if self.agents.get(id).await?.is_some() => {
                return Err(Error::Conflict(format!("Agent '{id}' already exists")));
            }
            Some(id) => id.to_owned(),
            None => {
                let base = format!("{}-{}", slug(&runner.name), slug(acp_agent));
                let (mut id, mut n) = (base.clone(), 2);
                while self.agents.get(&id).await?.is_some() {
                    id = format!("{base}-{n}");
                    n += 1;
                }
                id
            }
        };
        let machine = if runner.hostname.is_empty() { &runner.name } else { &runner.hostname };
        let definition = json!({
            "id": id,
            "name": name.map_or_else(|| format!("{acp_agent} on {}", runner.name), str::to_owned),
            "description": format!("{acp_agent} on {machine}, connected with acp-web-proxy"),
            "default_runtime": RuntimeKind::Runner,
            "runner_id": runner.id,
            "protocol": AgentProtocol::Acp,
            "acp_agent": acp_agent,
        });
        serde_json::from_value(definition).map_err(Error::internal)
    }

    /// Versions of every visible machine, for `GET …/proxy-version`; the
    /// server adds the release watcher's part.
    pub async fn versions(&self, caller: &Caller) -> Result<Value> {
        let default = self.updates.default_release().await?;
        let mut rows = Vec::new();
        for runner in self.list(caller).await? {
            let mut row = ProxyUpdates::summary(&runner, default.as_ref());
            row["id"] = json!(runner.id);
            row["name"] = json!(runner.name);
            row["agent_auth"] = json!(runner.logins());
            row["online"] = json!(self.hub.is_online(&runner.id).await?);
            rows.push(row);
        }
        Ok(json!({ "default": default, "runners": rows }))
    }

    pub fn require_admin(caller: &Caller, what: &str) -> Result<()> {
        if is_admin(caller) {
            Ok(())
        } else {
            Err(Error::Forbidden(format!("{what} needs admin permission")))
        }
    }

    /// Pin, or with no `tag` unpin, the release of some machines, or of all
    /// that follow the default.
    pub async fn set_version(
        &self,
        caller: &Caller,
        tag: Option<&str>,
        sha: Option<&str>,
        runner_ids: Option<&[String]>,
    ) -> Result<Value> {
        match runner_ids {
            None => Self::require_admin(caller, "Setting the default runner version")?,
            Some(ids) => {
                for id in ids {
                    self.require_owner(caller, &self.get(caller, id).await?)?;
                }
            }
        }
        let target = match tag.filter(|t| !t.is_empty()) {
            Some(tag) => {
                let (tag, sha) = self.updates.resolve(tag, sha).await?;
                let set_by = caller.subject().map(|s| s.id.clone());
                Some(ProxyRef { tag, sha, set_by, set_at: Some(Utc::now()) })
            }
            None => None,
        };
        let asked = self.updates.set_target(target.as_ref(), runner_ids).await?;
        let scope = if runner_ids.is_some() { "runners" } else { "default" };
        Ok(json!({ "target": target, "scope": scope, "asked": asked }))
    }

    fn require_owner(&self, caller: &Caller, runner: &Runner) -> Result<()> {
        if self.visibility.can_manage(caller, runner.standing()) {
            return Ok(());
        }
        Err(Error::Forbidden(format!("Only the owner of runner '{}' may update it", runner.title())))
    }

    /// Ask a machine again to move to its release.
    pub async fn update(&self, caller: &Caller, id: &str) -> Result<Value> {
        let runner = self.get(caller, id).await?;
        self.require_owner(caller, &runner)?;
        Ok(json!({ "runner_id": id, "outcome": self.updates.ask(id, true).await? }))
    }
}
