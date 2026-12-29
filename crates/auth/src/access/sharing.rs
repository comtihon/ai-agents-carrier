//! Opening a definition to a user or a workflow its visibility leaves out.

use carrier_core::model::{Caller, Grant, GrantAccess, GranteeType, Owned, ResourceKind, Visibility};
use carrier_core::ports::Versioned;
use carrier_core::{Error, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::catalog::Resource;
use super::scoped::{Scoped, MAX_RACES};
use crate::visibility::{can_change_visibility, can_see, team_of};

/// Who is to get what access.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GrantRequest {
    pub grantee_type: GranteeType,
    #[serde(default)]
    pub grantee_id: String,
    #[serde(default)]
    pub access: GrantAccess,
}

/// A user something can be granted to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UserCandidate {
    pub id: String,
    pub name: Option<String>,
    pub email: Option<String>,
}

/// A workflow something can be granted to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkflowCandidate {
    pub id: String,
    pub name: String,
    pub owner_name: Option<String>,
    pub visibility: Visibility,
}

/// Whom the caller could choose.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Candidates {
    pub users: Vec<UserCandidate>,
    pub workflows: Vec<WorkflowCandidate>,
}

/// Grants. They are managed by whoever may change the visibility; a grantee
/// may not grant further. Revoking takes effect with the next save or run that
/// relied on the grant.
impl<T: Owned> Scoped<T> {
    async fn to_share(&self, caller: &Caller, id: &str) -> Result<Versioned<T>> {
        if !T::RESOURCE.grantable() {
            return Err(Error::Invalid("Only datasource, agent, workflow can be granted".into()));
        }
        let opened = self.open(caller, id).await?;
        let (item, label) = (&opened.item, T::RESOURCE.label());
        if !can_change_visibility(caller, item.standing()) {
            return Err(Error::Forbidden(format!(
                "Only the owner of {label} '{id}', an admin of its team, or a super admin may share it"
            )));
        }
        if item.readonly() {
            return Err(Error::Invalid(format!("{} '{id}' is read-only and cannot be shared", T::RESOURCE.title())));
        }
        Ok(opened)
    }

    pub async fn grants(&self, caller: &Caller, id: &str) -> Result<Vec<Grant>> {
        Ok(std::mem::take(&mut self.to_share(caller, id).await?.item.ownership_mut().grants))
    }

    /// Grant access, or change the access of someone who has a grant.
    pub async fn grant(&self, caller: &Caller, id: &str, request: &GrantRequest) -> Result<Grant> {
        for _ in 0..MAX_RACES {
            let opened = self.to_share(caller, id).await?;
            if let Some(grant) = self.try_grant(caller, opened, request).await? {
                return Ok(grant);
            }
        }
        Err(Self::too_many_races(id))
    }

    /// `None` when someone else changed the definition meanwhile.
    async fn try_grant(&self, caller: &Caller, opened: Versioned<T>, request: &GrantRequest) -> Result<Option<Grant>> {
        let Versioned { mut item, version } = opened;
        let label = T::RESOURCE.label();
        let grantee = request.grantee_id.trim();
        if grantee.is_empty() {
            return Err(Error::Invalid("Say who to grant access to".into()));
        }
        let resource = Resource::of(&item);
        if resource.ownership.visibility == Visibility::Public {
            return Err(Error::Conflict(format!("A public {label} is open to everyone; it needs no grants")));
        }
        let grantee_name = match request.grantee_type {
            GranteeType::User => self.check_user(&resource, grantee).await?,
            GranteeType::Workflow => {
                if T::RESOURCE != ResourceKind::DataSource && request.access != GrantAccess::Read {
                    return Err(Error::Invalid(format!(
                        "A workflow can only use a {label} (access 'read'); grant read_write to a user to let them \
                         edit it"
                    )));
                }
                self.check_workflow(caller, &resource, grantee).await?
            }
        };

        let grants = &mut item.ownership_mut().grants;
        let same = |g: &Grant| g.grantee_type == request.grantee_type && g.grantee_id == grantee;
        let known = grants.iter().find(|g| same(g)).map(|g| g.id.clone());
        let by = caller.subject();
        let grant = Grant {
            id: known.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_owned()),
            grantee_type: request.grantee_type,
            grantee_id: grantee.to_owned(),
            grantee_name,
            access: request.access,
            granted_by: by.map(|s| s.id.clone()),
            granted_by_name: by.and_then(|s| s.name.clone()),
            granted_at: Some(Utc::now()),
        };
        grants.retain(|g| !same(g));
        grants.push(grant.clone());
        Ok(self.stored.replace_version(&item, &version).await?.then_some(grant))
    }

    /// The grantee's display name, if they need a grant at all.
    async fn check_user(&self, resource: &Resource, user_id: &str) -> Result<Option<String>> {
        if resource.ownership.owner_id.as_deref() == Some(user_id) {
            return Err(Error::Conflict("The owner already has full access".into()));
        }
        let Some(directory) = self.catalog.directory() else { return Ok(None) };
        let user = directory.user(user_id).await?;
        let user = user.ok_or_else(|| Error::Invalid(format!("User '{user_id}' not found")))?;
        let team = team_of(&resource.ownership);
        if team.is_some() && user.team_id.as_deref() == team {
            return Err(Error::Conflict(format!("User '{user_id}' is in its team and can already use it")));
        }
        Ok(user.name.or(user.email))
    }

    /// The workflow's name, if it needs a grant and the caller may know it.
    async fn check_workflow(&self, caller: &Caller, resource: &Resource, id: &str) -> Result<Option<String>> {
        if resource.kind == ResourceKind::Workflow && resource.id == id {
            return Err(Error::Conflict("A workflow can always use itself".into()));
        }
        let workflow = self.catalog.get(ResourceKind::Workflow, id).await?;
        let workflow = workflow.ok_or_else(|| Error::Invalid(format!("Workflow '{id}' not found")))?;
        if self.catalog.scope_violation(&workflow, resource).await?.is_none() {
            return Err(Error::Conflict(format!("Workflow '{id}' can already use this {}", resource.kind.label())));
        }
        Ok(can_see(caller, workflow.standing()).then(|| display_name(&workflow)))
    }

    /// Take back one grant; returns it.
    pub async fn revoke(&self, caller: &Caller, id: &str, grant_id: &str) -> Result<Grant> {
        for _ in 0..MAX_RACES {
            let Versioned { mut item, version } = self.to_share(caller, id).await?;
            let grants = &mut item.ownership_mut().grants;
            let at = grants.iter().position(|g| g.id == grant_id);
            let at = at.ok_or_else(|| Error::NotFound(format!("Grant '{grant_id}' not found")))?;
            let grant = grants.remove(at);
            if self.stored.replace_version(&item, &version).await? {
                return Ok(grant);
            }
        }
        Err(Self::too_many_races(id))
    }

    /// The grant of one grantee.
    pub async fn find_grant(
        &self,
        caller: &Caller,
        id: &str,
        grantee_type: GranteeType,
        grantee_id: &str,
    ) -> Result<Option<Grant>> {
        let grants = self.grants(caller, id).await?;
        Ok(grants.into_iter().find(|g| g.grantee_type == grantee_type && g.grantee_id == grantee_id))
    }

    /// Whom the caller could grant it to. A workflow they cannot see is not
    /// listed; it can still be granted to by id.
    pub async fn grant_candidates(&self, caller: &Caller, id: &str) -> Result<Candidates> {
        let resource = Resource::of(&self.to_share(caller, id).await?.item);
        let mut found = Candidates::default();
        if let Some(directory) = self.catalog.directory() {
            let team = team_of(&resource.ownership);
            for user in directory.users().await? {
                let owner = resource.ownership.owner_id.as_ref() == Some(&user.sub);
                if !owner && (team.is_none() || user.team_id.as_deref() != team) {
                    found.users.push(UserCandidate { id: user.sub, name: user.name, email: user.email });
                }
            }
        }
        for workflow in self.catalog.list(ResourceKind::Workflow).await? {
            let itself = resource.kind == ResourceKind::Workflow && resource.id == workflow.id;
            if itself || workflow.readonly || !can_see(caller, workflow.standing()) {
                continue;
            }
            if self.catalog.scope_violation(&workflow, &resource).await?.is_some() {
                found.workflows.push(WorkflowCandidate {
                    name: display_name(&workflow),
                    id: workflow.id,
                    owner_name: workflow.ownership.owner_name,
                    visibility: workflow.ownership.visibility,
                });
            }
        }
        found.workflows.sort_by_cached_key(|w| w.name.to_lowercase());
        Ok(found)
    }
}

fn display_name(workflow: &Resource) -> String {
    if workflow.name.is_empty() {
        workflow.id.clone()
    } else {
        workflow.name.clone()
    }
}
