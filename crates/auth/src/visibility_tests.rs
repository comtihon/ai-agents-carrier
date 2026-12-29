use super::*;
use crate::testing::{api_key, member, super_admin, user};
use carrier_core::model::{Grant, ResourceKind};

fn owned(visibility: Visibility, owner: Option<&str>, team: Option<&str>) -> Ownership {
    Ownership {
        visibility,
        owner_id: owner.map(str::to_owned),
        team_id: team.map(str::to_owned),
        ..Ownership::default()
    }
}

fn standing(kind: ResourceKind, ownership: &Ownership) -> Standing<'_> {
    Standing { kind, ownership, builtin: false, integration: None }
}

fn grant_to(ownership: &Ownership, id: &str, access: GrantAccess) -> Ownership {
    let grant = Grant {
        id: "g".into(),
        grantee_type: GranteeType::User,
        grantee_id: id.into(),
        grantee_name: None,
        access,
        granted_by: None,
        granted_by_name: None,
        granted_at: None,
    };
    Ownership { grants: vec![grant], ..ownership.clone() }
}

/// see, edit, manage, change visibility
fn rights(caller: &Caller, standing: Standing<'_>) -> [bool; 4] {
    [
        can_see(caller, standing),
        can_edit(caller, standing),
        can_manage(caller, standing.ownership),
        can_change_visibility(caller, standing),
    ]
}

#[test]
fn rights_follow_owner_team_and_visibility() {
    use ResourceKind::{Agent, Workflow};
    use Visibility::{Private, Public, Team};
    let private = owned(Private, Some("ann"), None);
    let public = owned(Public, Some("ann"), None);
    let team = owned(Team, Some("ann"), Some("t"));
    let legacy = owned(Public, None, None);
    let orphan = owned(Private, None, None);
    let all = [true; 4];
    let none = [false; 4];
    let see = [true, false, false, false];
    let (bob, mate) = (user("bob"), member("bob", "t", TeamRole::Member));
    let lead = member("bob", "t", TeamRole::Admin);
    let outsider = member("bob", "other", TeamRole::Admin);
    for (caller, kind, ownership, expected) in [
        (&user("ann"), Agent, &private, all),
        (&bob, Agent, &private, none),
        (&api_key(), Agent, &private, none),
        (&super_admin("sue"), Agent, &private, all),
        (&Caller::System, Agent, &private, all),
        (&bob, Agent, &public, see),
        (&api_key(), Agent, &public, see),
        (&bob, Agent, &legacy, all),
        (&api_key(), Agent, &legacy, all),
        (&bob, Agent, &orphan, none),
        (&api_key(), Agent, &orphan, none),
        (&super_admin("sue"), Agent, &orphan, all),
        (&mate, Agent, &team, see),
        (&mate, Workflow, &team, [true, true, false, false]),
        (&lead, Agent, &team, [true, false, false, true]),
        (&lead, Workflow, &team, [true, true, false, true]),
        (&outsider, Workflow, &team, none),
        (&bob, Workflow, &team, none),
    ] {
        assert_eq!(rights(caller, standing(kind, ownership)), expected, "{caller:?} {kind:?} {ownership:?}");
    }
    // A team left on something private again shares it with nobody.
    assert_eq!(rights(&mate, standing(Workflow, &owned(Private, Some("ann"), Some("t")))), none);
}

#[test]
fn a_grant_opens_what_visibility_hides() {
    use ResourceKind::{Agent, DataSource, Workflow};
    let private = owned(Visibility::Private, Some("ann"), None);
    let bob = user("bob");
    for (kind, access, edits) in [
        (Agent, GrantAccess::Read, false),
        (Agent, GrantAccess::ReadWrite, true),
        (Workflow, GrantAccess::ReadWrite, true),
        // Widens the operations that may be called, not who edits it.
        (DataSource, GrantAccess::ReadWrite, false),
    ] {
        let granted = grant_to(&private, "bob", access);
        let standing = standing(kind, &granted);
        assert_eq!(rights(&bob, standing), [true, edits, false, false], "{kind:?} {access:?}");
        assert!(!can_see_natively(&bob, standing));
        assert_eq!(caller_grant(&bob, &granted), Some(access));
        assert!(!can_see(&user("eve"), standing) && !can_see(&api_key(), standing));
    }
    // An empty id matches no grant.
    assert_eq!(granted(&grant_to(&private, "", GrantAccess::Read), GranteeType::User, ""), None);
}

#[test]
fn integration_workflows_exist_for_super_admins_only() {
    let public = grant_to(&owned(Visibility::Public, Some("ann"), None), "ann", GrantAccess::ReadWrite);
    let hidden = Standing { integration: Some("github"), ..standing(ResourceKind::Workflow, &public) };
    for caller in [user("ann"), member("ann", "t", TeamRole::Admin), api_key()] {
        assert!(!can_see(&caller, hidden) && !can_see_natively(&caller, hidden));
        assert!(!can_manage_integration(&caller));
    }
    for caller in [super_admin("sue"), Caller::System] {
        assert!(can_see(&caller, hidden) && can_manage_integration(&caller));
    }
}

#[test]
fn nobody_changes_what_is_built_in() {
    let public = owned(Visibility::Public, None, None);
    let builtin = Standing { builtin: true, ..standing(ResourceKind::Agent, &public) };
    for caller in [super_admin("sue"), Caller::System, user("ann")] {
        assert!(can_see(&caller, builtin));
        assert!(!can_edit(&caller, builtin) && !can_change_visibility(&caller, builtin));
    }
}

#[test]
fn super_admin_checks_say_what_was_refused() {
    require_super_admin(&Caller::System, "x").unwrap();
    require_super_admin(&super_admin("sue"), "x").unwrap();
    for caller in [user("ann"), api_key()] {
        let error = require_super_admin(&caller, "create teams").unwrap_err();
        assert!(matches!(&error, Error::Forbidden(m) if m == "Only a super admin may create teams"));
    }
}
