use super::*;
use crate::testing::{api_key, directory, member, super_admin, user, workflow};
use carrier_core::json;
use carrier_core::model::{Subject, Visibility, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_store::MemoryStore;

struct Setup {
    store: MemoryStore,
    directory: Arc<Directory>,
    teams: Teams,
}

/// Teams `red` and `blue`; `lead` administers red, `mate` is in it, `rival` is
/// in blue, `free` in none.
async fn setup() -> (Setup, String, String) {
    let store = MemoryStore::new();
    let directory = directory(&store);
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = Arc::new(store.repository());
    let catalog = Arc::new(Catalog::new(Some(directory.clone())).with(workflows));
    let teams = Teams::new(directory.clone(), catalog);
    let red = teams.create(&Caller::System, " red ").await.unwrap().id;
    let blue = teams.create(&Caller::System, "blue").await.unwrap().id;
    for (sub, membership) in [
        ("lead", Some((red.as_str(), TeamRole::Admin))),
        ("mate", Some((&red, TeamRole::Member))),
        ("rival", Some((&blue, TeamRole::Member))),
        ("free", None),
    ] {
        directory.set_membership(sub, membership).await.unwrap();
    }
    (Setup { store, directory, teams }, red, blue)
}

fn subs(team: &TeamInfo) -> Vec<&str> {
    team.members.iter().map(|m| m.sub.as_str()).collect()
}

fn text<T: std::fmt::Debug>(result: Result<T>) -> String {
    let error = result.unwrap_err();
    let kind = match &error {
        Error::Forbidden(_) => 403,
        Error::NotFound(_) => 404,
        Error::Conflict(_) => 409,
        Error::Invalid(_) => 422,
        other => panic!("{other:?}"),
    };
    format!("{kind} {error}")
}

#[tokio::test]
async fn super_admins_create_rename_and_delete_teams() {
    let (Setup { teams, directory, .. }, red, _) = setup().await;
    let sue = super_admin("sue");
    assert_eq!(teams.rename(&sue, &red, "crimson").await.unwrap().name, "crimson");
    assert_eq!(directory.team_names().await.unwrap()[&red], "crimson");
    assert!(text(teams.create(&sue, "blue").await).ends_with("A team named 'blue' already exists"));
    assert!(text(teams.rename(&sue, &red, "blue").await).starts_with("409"));
    teams.rename(&sue, &red, "crimson").await.unwrap();
    assert!(text(teams.create(&sue, "  ").await).contains("A team needs a name"));
    assert!(text(teams.rename(&sue, "gone", "x").await).contains("Team 'gone' not found"));

    teams.delete(&sue, &red).await.unwrap();
    assert!(directory.user("mate").await.unwrap().unwrap().membership().is_none());
    assert!(text(teams.delete(&sue, &red).await).starts_with("404"));
}

#[tokio::test]
async fn nobody_else_does() {
    let (Setup { teams, .. }, red, _) = setup().await;
    for caller in [user("free"), member("lead", &red, TeamRole::Admin), api_key()] {
        assert!(text(teams.create(&caller, "x").await).contains("Only a super admin may create teams"));
        assert!(text(teams.rename(&caller, &red, "x").await).contains("Only a super admin may rename teams"));
        assert!(text(teams.delete(&caller, &red).await).contains("Only a super admin may delete teams"));
        assert!(text(teams.delete_user(&caller, "mate").await).contains("Only a super admin may delete users"));
        let moved = teams.set_user_team(&caller, "mate", None, None).await;
        assert!(text(moved).contains("Only a super admin may change a user's team"));
    }
}

#[tokio::test]
async fn a_team_with_resources_stays() {
    let (Setup { teams, store, .. }, red, _) = setup().await;
    let mut shared = workflow("w", json!([]));
    shared.ownership.visibility = Visibility::Team;
    shared.ownership.team_id = Some(red.clone());
    store.repository::<WorkflowDefinition>().put(&shared).await.unwrap();
    let error = text(teams.delete(&super_admin("sue"), &red).await);
    assert!(error.contains("still has 1 resource(s) shared with it"), "{error}");
}

#[tokio::test]
async fn others_see_their_own_team_only() {
    let (Setup { teams, .. }, red, _) = setup().await;
    let names = |teams: Vec<TeamInfo>| teams.into_iter().map(|t| t.name).collect::<Vec<_>>();
    assert_eq!(names(teams.list(&super_admin("sue")).await.unwrap()), ["blue", "red"]);
    let own = teams.list(&member("mate", &red, TeamRole::Member)).await.unwrap();
    assert_eq!((own.len(), subs(&own[0])), (1, vec!["lead", "mate"]));
    assert!(teams.list(&user("free")).await.unwrap().is_empty());
    assert!(teams.list(&api_key()).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_team_admin_manages_members_within_limits() {
    let (Setup { teams, directory, .. }, red, blue) = setup().await;
    let lead = member("lead", &red, TeamRole::Admin);
    let added = teams.set_member(&lead, &red, "free", None).await.unwrap();
    assert_eq!(subs(&added), ["free", "lead", "mate"]);
    assert_eq!(subs(&teams.remove_member(&lead, &red, "free").await.unwrap()), ["lead", "mate"]);

    for (result, expected) in [
        (teams.set_member(&lead, &red, "rival", None).await, "409 User is in another team; only a super admin"),
        (teams.set_member(&lead, &blue, "free", None).await, "403 Only a super admin or an admin of this team"),
        (teams.set_member(&lead, &red, "mate", Some("admin")).await, "403 Only a super admin may make someone"),
        (teams.set_member(&lead, &red, "lead", Some("member")).await, "403 Only a super admin may change a team"),
        (teams.remove_member(&lead, &red, "lead").await, "403 Only a super admin may remove a team admin"),
        (teams.remove_member(&lead, &red, "rival").await, "404 User 'rival' is not a member of team"),
        (teams.set_member(&lead, &red, "free", Some("owner")).await, "422 Unknown role 'owner'; expected one of"),
        (
            teams.set_member(&member("mate", &red, TeamRole::Member), &red, "free", None).await,
            "403 Only a super admin or an admin of this team may manage its members",
        ),
    ] {
        let error = text(result);
        assert!(error.starts_with(expected), "{error} / {expected}");
    }
    assert_eq!(directory.team_of("rival").await.unwrap(), Some(blue));
}

#[tokio::test]
async fn super_admins_move_users_and_make_team_admins() {
    let (Setup { teams, directory, .. }, red, blue) = setup().await;
    let sue = super_admin("sue");
    teams.set_member(&sue, &red, "rival", Some("admin")).await.unwrap();
    let rival = directory.user("rival").await.unwrap().unwrap();
    assert_eq!(rival.membership(), Some((red.as_str(), TeamRole::Admin)));
    teams.remove_member(&sue, &red, "lead").await.unwrap();

    let info = teams.set_user_team(&sue, "free", Some(&blue), Some("admin")).await.unwrap();
    assert_eq!((info.team_name.as_deref(), info.team_role), (Some("blue"), Some(TeamRole::Admin)));
    assert_eq!(teams.set_user_team(&sue, "free", None, None).await.unwrap().team, None);
    assert!(text(teams.set_user_team(&sue, "nobody", None, None).await).contains("User 'nobody' not found"));
    assert!(text(teams.set_user_team(&sue, "free", Some("gone"), None).await).starts_with("404"));
    teams.delete_user(&sue, "free").await.unwrap();
    assert!(text(teams.delete_user(&sue, "free").await).contains("User 'free' not found"));
}

#[tokio::test]
async fn the_user_list_is_limited_to_whom_one_can_manage() {
    let (Setup { teams, .. }, red, _) = setup().await;
    let subs = |users: Vec<UserInfo>| users.into_iter().map(|u| u.sub).collect::<Vec<_>>();
    assert_eq!(subs(teams.users(&super_admin("sue")).await.unwrap()), ["free", "lead", "mate", "rival"]);
    let lead = member("lead", &red, TeamRole::Admin);
    assert_eq!(subs(teams.users(&lead).await.unwrap()), ["free", "lead", "mate"]);
    for caller in [member("mate", &red, TeamRole::Member), user("free"), api_key()] {
        assert!(text(teams.users(&caller).await).contains("Only a super admin or a team admin may list users"));
    }
}

#[tokio::test]
async fn callers_are_recorded_with_what_they_last_had() {
    let (Setup { teams, directory, .. }, red, _) = setup().await;
    let subject = |id: &str, roles: &[&str]| Subject {
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        ..crate::testing::subject(id)
    };
    let mate = directory.resolve(subject("mate", &["B", "A"])).await;
    assert_eq!(mate.team, Some((red.clone(), TeamRole::Member)));
    let first = directory.user("mate").await.unwrap().unwrap();
    directory.resolve(subject("mate", &["B", "A"])).await;
    assert_eq!(directory.user("mate").await.unwrap().unwrap(), first, "not written for every request");
    directory.resolve(subject("mate", &["C"])).await;
    assert_eq!(directory.user("mate").await.unwrap().unwrap().roles, Some(vec!["C".into()]));

    let new = directory.resolve(subject("new", &[])).await;
    assert_eq!(new.team, None);
    // Leaving a team counts from the next request on.
    directory.set_membership("mate", None).await.unwrap();
    assert_eq!(directory.resolve(subject("mate", &["C"])).await.team, None);

    let users = serde_json::to_value(teams.users(&Caller::System).await.unwrap()).unwrap();
    let mate = users.as_array().unwrap().iter().find(|u| u["sub"] == "mate").unwrap();
    assert_eq!((&mate["name"], &mate["roles"], &mate["team"]), (&json!("MATE"), &json!(["C"]), &json!(null)));
    let lead = users.as_array().unwrap().iter().find(|u| u["sub"] == "lead").unwrap();
    assert_eq!(lead["team"], json!({"id": red, "name": "red", "role": "admin"}));
    assert_eq!((&lead["team_role"], &lead["is_super_admin"]), (&json!("admin"), &json!(false)));
}

#[tokio::test]
async fn concurrent_changes_to_a_user_are_all_kept() {
    let (Setup { directory, .. }, red, _) = setup().await;
    let (a, b, c) = tokio::join!(
        directory.record_profile("free", Some("Free"), None),
        directory.set_membership("free", Some((&red, TeamRole::Member))),
        directory.record_profile("free", None, Some("free@example.com")),
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();
    let user = directory.user("free").await.unwrap().unwrap();
    assert_eq!((user.name.as_deref(), user.email.as_deref()), (Some("Free"), Some("free@example.com")));
    assert_eq!(user.team_id, Some(red));
}
