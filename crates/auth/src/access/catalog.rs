use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use carrier_core::model::{
    Caller, Grant, GrantAccess, GranteeType, Owned, Ownership, Reference, ResourceKind, Standing, Visibility,
};
use carrier_core::ports::Repository;
use carrier_core::{Error, Result};

use super::scoped::{Scoped, MAX_RACES};
use crate::directory::Directory;
use crate::visibility::{breadth, can_see, granted, team_of, visibility_name};

/// What access decisions need to know of a definition, whatever its type.
#[derive(Debug, Clone)]
pub struct Resource {
    pub kind: ResourceKind,
    pub id: String,
    pub name: String,
    pub ownership: Ownership,
    pub builtin: bool,
    pub readonly: bool,
    pub integration: Option<String>,
    pub references: Vec<Reference>,
    pub writing_operations: BTreeSet<String>,
}

impl Resource {
    pub fn of<T: Owned>(item: &T) -> Self {
        let standing = item.standing();
        Self {
            kind: T::RESOURCE,
            id: item.id().to_owned(),
            name: item.name().to_owned(),
            ownership: item.ownership().clone(),
            builtin: standing.builtin,
            readonly: item.readonly(),
            integration: standing.integration.map(str::to_owned),
            references: item.references(),
            writing_operations: item.writing_operations(),
        }
    }

    pub fn standing(&self) -> Standing<'_> {
        Standing {
            kind: self.kind,
            ownership: &self.ownership,
            builtin: self.builtin,
            integration: self.integration.as_deref(),
        }
    }

    fn uses(&self, kind: ResourceKind, id: &str) -> bool {
        self.references.iter().any(|r| r.kind == kind && r.id == id)
    }

    /// The access this has to `used` through a grant: one to this workflow, or
    /// one to its owner, which covers only what is private to them. Others who
    /// see it were granted nothing.
    fn access_by_grant(&self, used: &Resource) -> Option<GrantAccess> {
        let own = &self.ownership;
        let workflow = (self.kind == ResourceKind::Workflow)
            .then(|| granted(&used.ownership, GranteeType::Workflow, &self.id))
            .flatten();
        let owner = own.owner_id.as_deref().filter(|_| own.visibility == Visibility::Private);
        workflow.max(owner.and_then(|owner| granted(&used.ownership, GranteeType::User, owner)))
    }
}

/// One type's definitions, unfiltered.
#[async_trait]
trait Source: Send + Sync {
    async fn get(&self, id: &str) -> Result<Option<Resource>>;
    async fn list(&self) -> Result<Vec<Resource>>;
    /// Remove every grant to a workflow.
    async fn forget_workflow(&self, workflow_id: &str) -> Result<()>;
}

struct Stored<T: Owned>(Arc<dyn Repository<T>>);

#[async_trait]
impl<T: Owned> Source for Stored<T> {
    async fn get(&self, id: &str) -> Result<Option<Resource>> {
        Ok(self.0.get(id).await?.as_ref().map(Resource::of))
    }

    async fn list(&self) -> Result<Vec<Resource>> {
        Ok(self.0.list().await?.iter().map(Resource::of).collect())
    }

    async fn forget_workflow(&self, workflow_id: &str) -> Result<()> {
        let theirs = |g: &Grant| g.grantee_type == GranteeType::Workflow && g.grantee_id == workflow_id;
        let holds = |item: &T| item.ownership().grants.iter().any(theirs);
        for item in self.0.list().await?.iter().filter(|item| holds(item)) {
            let mut races = 0;
            while let Some(mut found) = self.0.get_versioned(item.id()).await?.filter(|found| holds(&found.item)) {
                found.item.ownership_mut().grants.retain(|g| !theirs(g));
                if self.0.replace_version(&found.item, &found.version).await? {
                    break;
                }
                races += 1;
                if races == MAX_RACES {
                    return Err(Scoped::<T>::too_many_races(item.id()));
                }
            }
        }
        Ok(())
    }
}

/// Told about every change to a definition, after it is stored, whichever
/// surface it came through. Without authentication everyone is
/// [`Caller::System`], so that says nothing about who made it.
#[async_trait]
pub trait ChangeObserver: Send + Sync {
    /// `ownership`: as stored now; `None` when it was deleted. Cannot refuse
    /// anything, and must not take long.
    async fn changed(&self, caller: &Caller, kind: ResourceKind, id: &str, ownership: Option<&Ownership>);
}

/// Every definition of the deployment, whoever may see it, and the rules for
/// one using another.
///
/// Whoever sees a definition can run it, and with it all it uses. So it may
/// only use what is at least as widely visible as itself:
///
/// * public: public ones;
/// * team: public ones and its team's;
/// * private: public ones, its owner's team's and its owner's private ones;
///
/// and whatever a grant opens to it.
#[derive(Default)]
pub struct Catalog {
    sources: BTreeMap<ResourceKind, Box<dyn Source>>,
    directory: Option<Arc<Directory>>,
    observer: OnceLock<Arc<dyn ChangeObserver>>,
}

impl Catalog {
    /// Without a directory nobody is in a team.
    pub fn new(directory: Option<Arc<Directory>>) -> Self {
        Self { sources: BTreeMap::new(), directory, observer: OnceLock::new() }
    }

    /// Include a type. References to a type that is not included are not
    /// checked.
    #[must_use]
    pub fn with<T: Owned>(mut self, repository: Arc<dyn Repository<T>>) -> Self {
        self.sources.insert(T::RESOURCE, Box::new(Stored(repository)));
        self
    }

    /// Tell `observer` about changes from now on. There is one; later ones are
    /// ignored.
    pub fn observe(&self, observer: Arc<dyn ChangeObserver>) {
        let _ = self.observer.set(observer);
    }

    pub(super) async fn changed(&self, caller: &Caller, kind: ResourceKind, id: &str, ownership: Option<&Ownership>) {
        if let Some(observer) = self.observer.get() {
            observer.changed(caller, kind, id, ownership).await;
        }
    }

    pub(super) fn directory(&self) -> Option<&Arc<Directory>> {
        self.directory.as_ref()
    }

    /// A definition, whoever may see it.
    pub async fn get(&self, kind: ResourceKind, id: &str) -> Result<Option<Resource>> {
        match self.sources.get(&kind) {
            Some(source) => source.get(id).await,
            None => Ok(None),
        }
    }

    /// Every definition of a kind, whoever may see it.
    pub async fn list(&self, kind: ResourceKind) -> Result<Vec<Resource>> {
        match self.sources.get(&kind) {
            Some(source) => source.list().await,
            None => Ok(Vec::new()),
        }
    }

    /// Ids of a kind the caller may not see, for excluding what belongs to
    /// them from a query.
    pub async fn hidden_ids(&self, caller: &Caller, kind: ResourceKind) -> Result<Vec<String>> {
        if matches!(caller, Caller::System) {
            return Ok(Vec::new());
        }
        let all = self.list(kind).await?;
        Ok(all.into_iter().filter(|r| !can_see(caller, r.standing())).map(|r| r.id).collect())
    }

    /// Whether something that belongs to a definition (a run, an approval) is
    /// visible. After the definition is deleted it is.
    pub async fn visible(&self, caller: &Caller, kind: ResourceKind, id: &str) -> Result<bool> {
        if matches!(caller, Caller::System) {
            return Ok(true);
        }
        Ok(self.get(kind, id).await?.is_none_or(|r| can_see(caller, r.standing())))
    }

    /// How many definitions are shared with a team.
    pub async fn shared_with_team(&self, team_id: &str) -> Result<usize> {
        let mut count = 0;
        for source in self.sources.values() {
            count += source.list().await?.iter().filter(|r| team_of(&r.ownership) == Some(team_id)).count();
        }
        Ok(count)
    }

    /// Why the visibility of `used` does not let `user` use it. Grants are not
    /// considered.
    pub async fn scope_violation(&self, user: &Resource, used: &Resource) -> Result<Option<String>> {
        let (own, label, id) = (user.kind.label(), used.kind.label(), &used.id);
        let (user_scope, used_scope) = (user.ownership.visibility, used.ownership.visibility);
        if breadth(used_scope) < breadth(user_scope) {
            let (wide, narrow) = (visibility_name(user_scope), visibility_name(used_scope));
            return Ok(Some(format!(
                "A {wide} {own} cannot use {narrow} {label} '{id}'. Widen the {label}, or narrow this {own}."
            )));
        }
        let cannot = |why: &str| Ok(Some(format!("This {own} cannot use {label} '{id}': {why}.")));
        match (used_scope, user_scope) {
            (Visibility::Team, Visibility::Team) if team_of(&user.ownership) != team_of(&used.ownership) => {
                cannot("it belongs to another team")
            }
            (Visibility::Team, Visibility::Private) => {
                let team = match (&self.directory, &user.ownership.owner_id) {
                    (Some(directory), Some(owner)) => directory.team_of(owner).await?,
                    _ => None,
                };
                if team.is_some() && team.as_deref() == team_of(&used.ownership) {
                    return Ok(None);
                }
                cannot("it belongs to a team its owner is not in")
            }
            (Visibility::Private, _) if used.ownership.owner_id != user.ownership.owner_id => {
                cannot("it is private to another user")
            }
            _ => Ok(None),
        }
    }

    /// Why `user` may not use `used` for `operations`.
    async fn violation(
        &self,
        user: &Resource,
        used: &Resource,
        operations: &BTreeSet<String>,
    ) -> Result<Option<String>> {
        let Some(problem) = self.scope_violation(user, used).await? else { return Ok(None) };
        Ok(match user.access_by_grant(used) {
            None => Some(problem),
            Some(access) => operations.iter().find_map(|operation| operation_denied(used, operation, Some(access))),
        })
    }

    /// Check what `resource`, about to be saved over `stored`, uses.
    ///
    /// Whoever may edit a definition may keep what it uses already, seen or
    /// not. A reference to nothing is not refused here; it fails when used.
    pub(super) async fn check_references(
        &self,
        caller: &Caller,
        resource: &Resource,
        stored: Option<&Resource>,
    ) -> Result<()> {
        for reference in &resource.references {
            let Reference { kind, id, operations } = reference;
            if *kind == resource.kind && *id == resource.id {
                continue;
            }
            let Some(target) = self.get(*kind, id).await? else { continue };
            let known = can_see(caller, target.standing())
                || resource.access_by_grant(&target).is_some()
                || stored.is_some_and(|s| s.uses(*kind, id));
            if !known {
                return Err(Error::Invalid(format!("{} '{id}' not found", kind.title())));
            }
            if let Some(problem) = self.violation(resource, &target, operations).await? {
                return Err(Error::Invalid(problem));
            }
        }
        Ok(())
    }

    /// Refuse to narrow `resource` while something it would leave out uses it.
    pub(super) async fn check_narrowing(&self, caller: &Caller, resource: &Resource) -> Result<()> {
        for referrer_kind in [ResourceKind::Workflow, ResourceKind::Agent] {
            for referrer in self.list(referrer_kind).await? {
                let itself = referrer.kind == resource.kind && referrer.id == resource.id;
                if itself || !referrer.uses(resource.kind, &resource.id) {
                    continue;
                }
                let allowed = self.scope_violation(&referrer, resource).await?.is_none()
                    || referrer.access_by_grant(resource).is_some();
                if allowed {
                    continue;
                }
                let label = referrer_kind.label();
                let who = if can_see(caller, referrer.standing()) {
                    format!("{} {label} '{}'", visibility_name(referrer.ownership.visibility), referrer.id)
                } else {
                    format!("a {label} you cannot see")
                };
                return Err(Error::Conflict(format!(
                    "Cannot make {} '{}' {}: {who} uses it.",
                    resource.kind.label(),
                    resource.id,
                    visibility_name(resource.ownership.visibility)
                )));
            }
        }
        Ok(())
    }

    /// Whether a run of `workflow` may use a definition now. Checked again at
    /// run time so that a revoked grant stops the next run.
    ///
    /// Workflows without an owner (from a file or repository) are trusted like
    /// the deployment itself: only a `read` grant restricts them.
    pub async fn check_use(
        &self,
        caller: &Caller,
        workflow: &Resource,
        kind: ResourceKind,
        id: &str,
        operation: Option<&str>,
    ) -> Result<()> {
        let missing = || Error::NotFound(format!("{} '{id}' not found", kind.title()));
        let used = self.get(kind, id).await?.ok_or_else(missing)?;
        let access = workflow.access_by_grant(&used);
        if !can_see(caller, used.standing()) && access.is_none() {
            return Err(missing());
        }
        let Some(problem) = self.scope_violation(workflow, &used).await? else { return Ok(()) };
        if access.is_none() && workflow.ownership.owner_id.is_some() {
            return Err(Error::Forbidden(problem));
        }
        let denied = operation.and_then(|operation| operation_denied(&used, operation, access));
        denied.map_or(Ok(()), |why| Err(Error::Forbidden(why)))
    }

    /// Forget the grants to a deleted workflow, so that a new one with its id
    /// does not get them.
    pub(super) async fn forget_workflow(&self, workflow_id: &str) -> Result<()> {
        for (kind, source) in &self.sources {
            if kind.grantable() {
                source.forget_workflow(workflow_id).await?;
            }
        }
        Ok(())
    }
}

/// Why a grant of `access` does not cover an operation of a data source.
/// `None` as `access`: not used through a grant, so nothing is restricted.
pub fn operation_denied(source: &Resource, operation: &str, access: Option<GrantAccess>) -> Option<String> {
    let denied = access == Some(GrantAccess::Read) && source.writing_operations.contains(operation);
    denied.then(|| {
        format!("Operation '{operation}' of data source '{}' writes, and only read access to it was granted", source.id)
    })
}
