//! Who may see and change a definition. Pure rules, no lookups.
//!
//! A definition is `public` (everyone uses it), `team` (one team's) or
//! `private` (its owner's). For anyone else it does not exist. A grant opens
//! it to a user or workflow its visibility leaves out. An integration's
//! workflows and agents act with carrier's own credentials and are seen only by
//! those who may configure the integration, whatever their visibility says.

use crate::approvals::can_approve;
use carrier_core::model::Owned;
use carrier_core::model::{
    Caller, GrantAccess, GranteeType, Ownership, Standing, Subject, TeamRole, Visibility, WorkflowDefinition,
};
use carrier_core::ports::AccessPolicy;
use carrier_core::{Error, Result};

/// How many people a visibility covers, for comparing two.
pub fn breadth(visibility: Visibility) -> u8 {
    match visibility {
        Visibility::Private => 0,
        Visibility::Team => 1,
        Visibility::Public => 2,
    }
}

/// The lower-case name of a visibility.
pub fn visibility_name(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Private => "private",
        Visibility::Team => "team",
        Visibility::Public => "public",
    }
}

/// The team a definition is shared with. A `team_id` left over on one that is
/// not shared with a team means nothing.
pub fn team_of(ownership: &Ownership) -> Option<&str> {
    ownership.team_id.as_deref().filter(|t| ownership.visibility == Visibility::Team && !t.is_empty())
}

/// The access a grant gives `grantee`.
pub fn granted(ownership: &Ownership, grantee: GranteeType, id: &str) -> Option<GrantAccess> {
    let matching = |g: &&carrier_core::model::Grant| g.grantee_type == grantee && g.grantee_id == id;
    ownership.grants.iter().find(matching).filter(|_| !id.is_empty()).map(|g| g.access)
}

/// The access the caller's own grant gives them.
pub fn caller_grant(caller: &Caller, ownership: &Ownership) -> Option<GrantAccess> {
    granted(ownership, GranteeType::User, &caller.subject()?.id)
}

fn is_unrestricted(caller: &Caller) -> bool {
    match caller {
        Caller::System => true,
        Caller::ApiKey { .. } => false,
        Caller::User { subject, .. } => subject.is_super_admin,
    }
}

pub(crate) fn owns(subject: &Subject, ownership: &Ownership) -> bool {
    !subject.id.is_empty() && ownership.owner_id.as_deref() == Some(&subject.id)
}

/// The role `subject` has in the team the definition is shared with.
pub(crate) fn team_role(subject: &Subject, ownership: &Ownership) -> Option<TeamRole> {
    let shared_with = team_of(ownership)?;
    subject.team.as_ref().filter(|(team, _)| team == shared_with).map(|(_, role)| *role)
}

/// Whether the caller may configure an integration.
pub fn can_manage_integration(caller: &Caller) -> bool {
    is_unrestricted(caller)
}

/// Whether the caller may know that the definition exists.
pub fn can_see(caller: &Caller, standing: Standing<'_>) -> bool {
    let grant = caller_grant(caller, standing.ownership);
    can_see_natively(caller, standing) || (grant.is_some() && standing.integration.is_none())
}

/// [`can_see`] without the caller's own grant.
pub fn can_see_natively(caller: &Caller, standing: Standing<'_>) -> bool {
    if is_unrestricted(caller) {
        return true;
    }
    if standing.integration.is_some() {
        return false;
    }
    is_open_to(caller, standing.ownership)
}

/// Whether the visibility alone opens something to the caller, whatever it is.
pub fn is_open_to(caller: &Caller, ownership: &Ownership) -> bool {
    is_unrestricted(caller)
        || ownership.visibility == Visibility::Public
        || caller.subject().is_some_and(|s| owns(s, ownership) || team_role(s, ownership).is_some())
}

/// Whether the caller may delete the definition: its owner or a super admin.
/// One without an owner belongs to everyone while it is public.
pub fn can_manage(caller: &Caller, ownership: &Ownership) -> bool {
    is_unrestricted(caller)
        || match &ownership.owner_id {
            None => ownership.visibility == Visibility::Public,
            Some(_) => caller.subject().is_some_and(|s| owns(s, ownership)),
        }
}

/// Whether the caller may change the content: whoever may manage it, its team
/// for kinds a team edits together, and `read_write` grantees for kinds a
/// grant opens to editing.
pub fn can_edit(caller: &Caller, standing: Standing<'_>) -> bool {
    let Standing { kind, ownership, builtin, .. } = standing;
    if builtin {
        return false;
    }
    can_manage(caller, ownership)
        || (kind.team_editable() && caller.subject().is_some_and(|s| team_role(s, ownership).is_some()))
        || (kind.grant_edits() && caller_grant(caller, ownership) == Some(GrantAccess::ReadWrite))
}

/// Whether the caller may change who sees the definition: whoever may manage
/// it, and the admins of the team it is shared with.
pub fn can_change_visibility(caller: &Caller, standing: Standing<'_>) -> bool {
    let Standing { ownership, builtin, .. } = standing;
    !builtin
        && (can_manage(caller, ownership)
            || caller.subject().is_some_and(|s| team_role(s, ownership) == Some(TeamRole::Admin)))
}

/// Refuse everyone but super admins. `action` completes "Only a super admin
/// may …".
pub fn require_super_admin(caller: &Caller, action: &str) -> Result<()> {
    if is_unrestricted(caller) {
        return Ok(());
    }
    Err(Error::Forbidden(format!("Only a super admin may {action}")))
}

/// These rules as the port other crates decide with.
#[derive(Debug, Clone, Copy, Default)]
pub struct VisibilityRules;

impl AccessPolicy for VisibilityRules {
    fn can_see(&self, caller: &Caller, workflow: &WorkflowDefinition) -> bool {
        can_see(caller, workflow.standing())
    }

    fn can_approve(&self, caller: &Caller, workflow: Option<&WorkflowDefinition>, approvers: &[String]) -> bool {
        can_approve(caller, workflow.map(|workflow| &workflow.ownership), approvers)
    }

    fn can_manage_integration(&self, caller: &Caller, _integration: &str) -> bool {
        can_manage_integration(caller)
    }
}

#[cfg(test)]
#[path = "visibility_tests.rs"]
mod tests;
