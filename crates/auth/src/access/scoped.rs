use std::future::Future;
use std::sync::Arc;

use carrier_core::model::{Caller, GrantAccess, GranteeType, Owned, Ownership, ResourceKind, Standing, Visibility};
use carrier_core::ports::{Repository, Versioned};
use carrier_core::{Error, Object, Result, Value};
use chrono::Utc;
use serde::Serialize;

use super::catalog::{Catalog, Resource};
use crate::directory::{Directory, TeamNames};
use crate::visibility::{
    breadth, caller_grant, can_change_visibility, can_edit, can_manage, can_manage_integration, can_see, granted,
    team_of,
};

/// The visibility a save asks for. What is not said stays as stored, or gets
/// the default for a new definition.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScopeRequest {
    pub visibility: Option<Visibility>,
    /// Only super admins may name a team other than their own.
    pub team_id: Option<String>,
}

impl ScopeRequest {
    /// From a request body, where `null` counts as not said.
    pub fn from_body(body: &Object) -> Result<Self> {
        let given = |name: &str| body.get(name).filter(|v| !v.is_null());
        let visibility = given("visibility").map(|v| serde_json::from_value(v.clone())).transpose();
        let visibility =
            visibility.map_err(|_| Error::Invalid("visibility must be 'public', 'team' or 'private'".into()))?;
        let team_id = match given("team_id").map(Value::as_str) {
            Some(None) => return Err(Error::Invalid("team_id must be a string".into())),
            Some(Some(team)) => Some(team.to_owned()),
            None => None,
        };
        Ok(Self { visibility, team_id })
    }
}

/// The fields of a response that depend on who asks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CallerFields {
    pub can_edit: bool,
    pub team_name: Option<String>,
    /// The caller's own grant. Absent for kinds that cannot be granted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted_access: Option<Option<GrantAccess>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_share: Option<bool>,
}

impl CallerFields {
    /// `teams`: from [`crate::directory::Directory::team_names`].
    pub fn of(caller: &Caller, standing: Standing<'_>, teams: &TeamNames) -> Self {
        let grantable = standing.kind.grantable();
        Self {
            can_edit: can_edit(caller, standing),
            team_name: team_of(standing.ownership).and_then(|team| teams.get(team).cloned()),
            granted_access: grantable.then(|| caller_grant(caller, standing.ownership)),
            can_share: grantable.then(|| can_change_visibility(caller, standing)),
        }
    }
}

/// How often a change starts again because others were faster.
pub(super) const MAX_RACES: u32 = 50;

/// Stored definitions of one type as one caller may see and change them.
///
/// Every surface goes through this, so none can disagree about access. Reads
/// hide what the caller may not see. Writes set the owner of a new definition
/// and keep that of a stored one, never change grants or where the definition
/// comes from, and check what the definition uses and what uses it. A write
/// replaces exactly the version these checks were made on.
pub struct Scoped<T: Owned> {
    pub(super) stored: Arc<dyn Repository<T>>,
    pub(super) catalog: Arc<Catalog>,
}

impl<T: Owned> Clone for Scoped<T> {
    fn clone(&self) -> Self {
        Self { stored: Arc::clone(&self.stored), catalog: Arc::clone(&self.catalog) }
    }
}

impl<T: Owned> Scoped<T> {
    /// `catalog` should include `stored` and every type a `T` refers to or is
    /// used by.
    pub fn new(stored: Arc<dyn Repository<T>>, catalog: Arc<Catalog>) -> Self {
        Self { stored, catalog }
    }

    pub(super) fn missing(id: &str) -> Error {
        Error::NotFound(format!("{} '{id}' not found", T::RESOURCE.title()))
    }

    pub(super) fn too_many_races(id: &str) -> Error {
        let title = T::RESOURCE.title();
        Error::Conflict(format!("{title} '{id}' is being changed by too many others; try again"))
    }

    /// [`Self::get`], to be changed.
    pub(super) async fn open(&self, caller: &Caller, id: &str) -> Result<Versioned<T>> {
        let found = self.stored.get_versioned(id).await?;
        found.filter(|f| can_see(caller, f.item.standing())).ok_or_else(|| Self::missing(id))
    }

    pub async fn list(&self, caller: &Caller) -> Result<Vec<T>> {
        let mut all = self.stored.list().await?;
        all.retain(|item| can_see(caller, item.standing()));
        Ok(all)
    }

    /// `None` as well when the caller may not see it.
    pub async fn find(&self, caller: &Caller, id: &str) -> Result<Option<T>> {
        Ok(self.stored.get(id).await?.filter(|item| can_see(caller, item.standing())))
    }

    /// [`Self::find`], or [`Error::NotFound`].
    pub async fn get(&self, caller: &Caller, id: &str) -> Result<T> {
        self.find(caller, id).await?.ok_or_else(|| Self::missing(id))
    }

    /// A definition by name among those the caller sees. Someone else's
    /// private one neither blocks a name nor shows by blocking it.
    pub async fn find_by_name(&self, caller: &Caller, name: &str) -> Result<Option<T>> {
        Ok(self.list(caller).await?.into_iter().find(|item| item.name() == name))
    }

    /// [`Self::find`] for a workflow being edited or run by the caller: also
    /// what is granted to that workflow.
    pub async fn find_for_workflow(&self, caller: &Caller, workflow_id: &str, id: &str) -> Result<Option<T>> {
        let item = self.stored.get(id).await?;
        Ok(item.filter(|item| can_see(caller, item.standing()) || granted_to(item, workflow_id)))
    }

    /// What is granted to a workflow and the caller cannot see otherwise.
    pub async fn granted_to_workflow(&self, caller: &Caller, workflow_id: &str) -> Result<Vec<T>> {
        let mut all = self.stored.list().await?;
        all.retain(|item| granted_to(item, workflow_id) && !can_see(caller, item.standing()));
        Ok(all)
    }

    /// Save a new definition, or replace one the caller may edit.
    pub async fn create(&self, caller: &Caller, mut item: T, scope: &ScopeRequest) -> Result<T> {
        let id = item.id().to_owned();
        let taken = || Error::Conflict(format!("The id '{id}' is already taken; choose another"));
        let Some(stored) = self.stored.get_versioned(&id).await? else {
            item.check_new_id()?;
            Self::keep_origin(caller, &mut item, None);
            let item = self.prepared(caller, item, None, scope).await?;
            return match self.stored.insert(&item).await {
                Ok(()) => {
                    self.changed(caller, &item).await;
                    Ok(item)
                }
                Err(Error::Conflict(_)) => Err(taken()),
                Err(error) => Err(error),
            };
        };
        // Whose it is stays unsaid.
        if !can_see(caller, stored.item.standing()) {
            return Err(taken());
        }
        Self::check_changeable(caller, &stored.item)?;
        Self::check_editable(caller, &stored.item)?;
        self.overwrite(caller, item, stored, scope).await
    }

    /// Replace a stored definition with one that was made without looking at
    /// it. [`Error::Conflict`] when someone else changes the content in the
    /// meantime. A change of the stored definition is for [`Self::edit`].
    pub async fn update(&self, caller: &Caller, item: T, scope: &ScopeRequest) -> Result<T> {
        let stored = self.open(caller, item.id()).await?;
        self.overwrite(caller, item, stored, scope).await
    }

    /// Change a stored definition without losing anybody else's change:
    /// `change` turns what is stored into what is to be stored, and runs again
    /// on the newer definition when someone was faster. It must therefore
    /// decide everything on its argument, and may be repeated.
    pub async fn edit<F, C>(&self, caller: &Caller, id: &str, scope: &ScopeRequest, change: F) -> Result<T>
    where
        F: Fn(T) -> C + Send + Sync,
        C: Future<Output = Result<T>> + Send,
    {
        for _ in 0..MAX_RACES {
            let stored = self.open(caller, id).await?;
            Self::check_changeable(caller, &stored.item)?;
            let item = change(stored.item.clone()).await?;
            if let Some(saved) = self.replace(caller, item, &stored, scope).await? {
                return Ok(saved);
            }
        }
        Err(Self::too_many_races(id))
    }

    async fn overwrite(&self, caller: &Caller, item: T, mut stored: Versioned<T>, scope: &ScopeRequest) -> Result<T> {
        let id = item.id();
        for _ in 0..MAX_RACES {
            if let Some(saved) = self.replace(caller, item.clone(), &stored, scope).await? {
                return Ok(saved);
            }
            let now = self.open(caller, id).await?;
            if !same_content(&stored.item, &now.item)? {
                return Err(Error::Conflict(format!(
                    "{} '{id}' was changed by someone else at the same moment; load it again and repeat your change",
                    T::RESOURCE.title()
                )));
            }
            // Only its grants or its visibility: decide again on these.
            stored = now;
        }
        Err(Self::too_many_races(id))
    }

    /// Check `item` against the version `stored` and replace that version.
    /// `None` when it is outdated.
    async fn replace(
        &self,
        caller: &Caller,
        item: T,
        stored: &Versioned<T>,
        scope: &ScopeRequest,
    ) -> Result<Option<T>> {
        let item = self.checked(caller, item, &stored.item, scope).await?;
        if !self.stored.replace_version(&item, &stored.version).await? {
            return Ok(None);
        }
        self.changed(caller, &item).await;
        Ok(Some(item))
    }

    pub(super) async fn changed(&self, caller: &Caller, item: &T) {
        self.catalog.changed(caller, T::RESOURCE, item.id(), Some(item.ownership())).await;
    }

    /// `item` as it may replace `stored`, or why it may not. Every reason
    /// there is to refuse a change is found here.
    pub(super) async fn checked(&self, caller: &Caller, mut item: T, stored: &T, scope: &ScopeRequest) -> Result<T> {
        Self::check_changeable(caller, stored)?;
        Self::keep_origin(caller, &mut item, Some(stored));
        // The admins of its team may change who sees it, and nothing else.
        let only_scope = can_change_visibility(caller, stored.standing()) && same_content(stored, &item)?;
        if !only_scope {
            Self::check_editable(caller, stored)?;
        }
        self.prepared(caller, item, Some(stored), scope).await
    }

    fn keep_origin(caller: &Caller, item: &mut T, stored: Option<&T>) {
        if !matches!(caller, Caller::System) {
            item.keep_origin(stored, false);
        }
    }

    /// Refuse what is not up to any person: carrier's own definitions, and
    /// those synced from elsewhere.
    fn check_changeable(caller: &Caller, stored: &T) -> Result<()> {
        let (title, id) = (T::RESOURCE.title(), stored.id());
        if stored.builtin() {
            return Err(Error::Forbidden(format!(
                "{title} '{id}' is built into carrier and cannot be changed or deleted; create your own {} instead",
                T::RESOURCE.label()
            )));
        }
        if stored.readonly() && !matches!(caller, Caller::System) {
            return Err(Error::Forbidden(format!("{title} '{id}' is read-only")));
        }
        Ok(())
    }

    /// These marks take a definition away from its owner, so they are never
    /// accepted from someone who could not do that anyway.
    fn check_marks(caller: &Caller, item: &T) -> Result<()> {
        let marked = item.builtin() || item.readonly() || item.standing().integration.is_some();
        if marked && !can_manage_integration(caller) {
            return Err(Error::Forbidden(format!(
                "Only carrier decides whether {} '{}' is built in, read-only or an integration's",
                T::RESOURCE.label(),
                item.id()
            )));
        }
        Ok(())
    }

    fn check_editable(caller: &Caller, stored: &T) -> Result<()> {
        if can_edit(caller, stored.standing()) {
            return Ok(());
        }
        let (label, id) = (T::RESOURCE.label(), stored.id());
        Err(Error::Forbidden(format!("Only the owner of {label} '{id}' (or a super admin) may change it")))
    }

    pub async fn delete(&self, caller: &Caller, id: &str) -> Result<()> {
        self.check_delete(caller, id).await?;
        self.remove(caller, id).await
    }

    pub(super) fn check_deletable(caller: &Caller, stored: &T) -> Result<()> {
        Self::check_changeable(caller, stored)?;
        if can_manage(caller, stored.ownership()) {
            return Ok(());
        }
        let (label, id) = (T::RESOURCE.label(), stored.id());
        Err(Error::Forbidden(format!("Only the owner of {label} '{id}' (or a super admin) may delete it")))
    }

    pub(super) async fn remove(&self, caller: &Caller, id: &str) -> Result<()> {
        self.stored.delete(id).await?;
        self.catalog.changed(caller, T::RESOURCE, id, None).await;
        if T::RESOURCE == ResourceKind::Workflow {
            self.catalog.forget_workflow(id).await?;
        }
        Ok(())
    }

    /// `item` with the ownership and times it is to be stored with, once
    /// everything about it has been checked.
    async fn prepared(&self, caller: &Caller, mut item: T, stored: Option<&T>, scope: &ScopeRequest) -> Result<T> {
        Self::check_marks(caller, &item)?;
        let before = stored.map(Owned::ownership);
        let mut next = before.cloned().unwrap_or_default();
        next.visibility = scope.visibility.unwrap_or(match (before, caller) {
            (Some(before), _) => before.visibility,
            // What someone in particular creates is theirs until shared.
            (None, Caller::User { .. }) => Visibility::Private,
            (None, _) => Visibility::Public,
        });
        // Something nobody owns becomes the property of whoever hides it.
        let claimed = before.is_none() || (next.visibility != Visibility::Public && next.owner_id.is_none());
        if let (true, Some(subject)) = (claimed, caller.subject()) {
            next.owner_id = Some(subject.id.clone());
            next.owner_name.clone_from(&subject.name);
        }
        next.team_id = match next.visibility {
            Visibility::Team => {
                let directory = self.catalog.directory().map(Arc::as_ref);
                let stored = before.and_then(team_of);
                Some(team_to_share(directory, caller, scope.team_id.as_deref(), stored).await?)
            }
            _ => None,
        };

        let moved = |before: &Ownership| before.visibility != next.visibility || team_of(before) != team_of(&next);
        if let Some(stored) = stored.filter(|s| moved(s.ownership())) {
            if !can_change_visibility(caller, stored.standing()) {
                return Err(Error::Forbidden(format!(
                    "Only the owner of {} '{}', an admin of its team, or a super admin may change who can see it",
                    T::RESOURCE.label(),
                    stored.id()
                )));
            }
        }
        let narrowed = match before {
            None => next.visibility != Visibility::Public,
            Some(before) => {
                breadth(next.visibility) < breadth(before.visibility)
                    || (next.visibility == Visibility::Team && team_of(&next) != team_of(before))
            }
        };
        *item.ownership_mut() = next;
        item.stamp(stored, Utc::now());

        if !matches!(caller, Caller::System) {
            let resource = Resource::of(&item);
            let stored = stored.map(Resource::of);
            self.catalog.check_references(caller, &resource, stored.as_ref()).await?;
            if narrowed {
                self.catalog.check_narrowing(caller, &resource).await?;
            }
        }
        Ok(item)
    }
}

/// The team something saved as `team` belongs to: the `stored` one, a super
/// admin's choice, or the caller's own.
pub async fn team_to_share(
    directory: Option<&Directory>,
    caller: &Caller,
    requested: Option<&str>,
    stored: Option<&str>,
) -> Result<String> {
    let requested = requested.filter(|t| !t.is_empty());
    if let Some(stored) = stored.filter(|_| requested.is_none() || requested == stored) {
        return Ok(stored.to_owned());
    }
    let own = caller.subject().and_then(|s| s.team.as_ref()).map(|(team, _)| team.as_str());
    let chooses = match caller {
        Caller::System => true,
        Caller::ApiKey { .. } => false,
        Caller::User { subject, .. } => subject.is_super_admin,
    };
    if chooses {
        let team = requested.or(own);
        let team = team.ok_or_else(|| Error::Invalid("team_id required: say which team to share with".into()))?;
        if let Some(directory) = directory {
            if directory.team(team).await?.is_none() {
                return Err(Error::Invalid(format!("Team '{team}' not found")));
            }
        }
        return Ok(team.to_owned());
    }
    if requested.is_some() && requested != own {
        return Err(Error::Forbidden("You can only share with your own team".into()));
    }
    own.map(str::to_owned).ok_or_else(|| Error::Invalid("You are not in a team, so you cannot share with one".into()))
}

fn granted_to<T: Owned>(item: &T, workflow_id: &str) -> bool {
    granted(item.ownership(), GranteeType::Workflow, workflow_id).is_some()
}

/// Whether two versions differ in nothing but who sees them and when they were
/// saved.
pub(super) fn same_content<T: Owned>(stored: &T, item: &T) -> Result<bool> {
    let content = |item: &T| -> Result<Value> {
        let mut fields = serde_json::to_value(item).map_err(Error::internal)?;
        if let Some(fields) = fields.as_object_mut() {
            for name in ["visibility", "team_id", "owner_id", "owner_name", "grants", "created_at", "updated_at"] {
                fields.remove(name);
            }
        }
        Ok(fields)
    };
    Ok(content(stored)? == content(item)?)
}
