use carrier_core::model::BUILTIN_AGENT_IDS;

use super::*;
use Visibility::{Private, Public, Team};

fn ids<T: Owned>(items: Result<Vec<T>>) -> Vec<String> {
    let mut ids: Vec<_> = items.unwrap().iter().map(|i| i.id().to_owned()).collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn new_definitions_belong_to_their_creator() {
    let s = setup().await;
    let mut forged = agent("a");
    forged.ownership.owner_id = Some("someone".into());
    forged.ownership.grants =
        vec![serde_json::from_value(json!({"id": "g", "grantee_type": "user", "grantee_id": "eve"})).unwrap()];
    let saved = s.agents.create(&ann(), forged, &UNSAID).await.unwrap();
    let expected = Ownership {
        visibility: Private,
        owner_id: Some("ann".into()),
        owner_name: Some("ANN".into()),
        ..Ownership::default()
    };
    assert_eq!(saved.ownership, expected);
    assert!(saved.created_at.is_some() && saved.updated_at.is_some());
    // Nobody in particular creates for everyone.
    for (id, caller) in [("b", api_key()), ("c", Caller::System)] {
        let saved = s.agents.create(&caller, agent(id), &UNSAID).await.unwrap();
        assert_eq!(saved.ownership, Ownership::default());
    }
}

#[tokio::test]
async fn hidden_definitions_do_not_exist() {
    let s = setup().await;
    s.agents.create(&ann(), agent("private"), &UNSAID).await.unwrap();
    s.agents.create(&ann(), agent("team"), &scope(Team)).await.unwrap();
    s.agents.create(&ann(), agent("public"), &scope(Public)).await.unwrap();
    for (caller, visible) in [
        (ann(), vec!["private", "public", "team"]),
        (bob(), vec!["public", "team"]),
        (eve(), vec!["public"]),
        (api_key(), vec!["public"]),
        (super_admin("sue"), vec!["private", "public", "team"]),
        (Caller::System, vec!["private", "public", "team"]),
    ] {
        assert_eq!(ids(s.agents.list(&caller).await), visible, "{caller:?}");
        for id in ["private", "team", "public"] {
            assert_eq!(s.agents.find(&caller, id).await.unwrap().is_some(), visible.contains(&id));
        }
    }
    assert_refused(s.agents.get(&eve(), "private").await, "404 Agent 'private' not found");
    assert_refused(s.agents.update(&eve(), agent("private"), &UNSAID).await, "404 Agent 'private' not found");
    assert_refused(s.agents.delete(&eve(), "private").await, "404 Agent 'private' not found");
    assert_refused(s.agents.update(&eve(), agent("nothing"), &UNSAID).await, "404 Agent 'nothing' not found");
    let taken = s.agents.create(&eve(), agent("private"), &UNSAID).await;
    assert_refused(taken, "409 The id 'private' is already taken; choose another");

    let hidden = s.catalog.hidden_ids(&eve(), ResourceKind::Agent).await.unwrap();
    assert_eq!(BTreeSet::from_iter(hidden), ["private", "team"].map(str::to_owned).into());
    assert!(s.catalog.hidden_ids(&Caller::System, ResourceKind::Agent).await.unwrap().is_empty());
    assert!(!s.catalog.visible(&eve(), ResourceKind::Agent, "private").await.unwrap());
    assert!(s.catalog.visible(&eve(), ResourceKind::Agent, "deleted").await.unwrap());
}

#[tokio::test]
async fn nobody_creates_an_agent_with_the_id_of_a_built_in_one() {
    let s = setup().await;
    for id in BUILTIN_AGENT_IDS {
        for caller in [ann(), super_admin("sue"), api_key(), Caller::System] {
            let refused = s.agents.create(&caller, agent(id), &UNSAID).await;
            assert_refused(refused, &format!("422 The id '{id}' is reserved"));
        }
        // One from before stays its owner's.
        let mut before = agent(id);
        before.ownership.owner_id = Some("ann".into());
        before.ownership.visibility = Private;
        s.store.repository::<AgentDefinition>().insert(&before).await.unwrap();
        let renamed = AgentDefinition { name: "Mine".into(), ..before };
        assert_eq!(s.agents.update(&ann(), renamed, &UNSAID).await.unwrap().name, "Mine");
        s.agents.delete(&ann(), id).await.unwrap();
    }
    s.workflows.create(&ann(), workflow(BUILTIN_AGENT_IDS[0], json!([])), &UNSAID).await.unwrap();
}

#[tokio::test]
async fn names_are_looked_up_among_what_one_sees() {
    let s = setup().await;
    let named = |id: &str| AgentDefinition { name: "same".into(), ..agent(id) };
    s.agents.create(&ann(), named("a"), &UNSAID).await.unwrap();
    assert!(s.agents.find_by_name(&eve(), "same").await.unwrap().is_none());
    s.agents.create(&eve(), named("e"), &UNSAID).await.unwrap();
    assert_eq!(s.agents.find_by_name(&eve(), "same").await.unwrap().unwrap().id, "e");
}

#[tokio::test]
async fn a_save_keeps_owner_visibility_and_creation() {
    let s = setup().await;
    s.agents.create(&ann(), agent("a"), &scope(Public)).await.unwrap();
    let first = s.agents.get(&ann(), "a").await.unwrap();
    assert_refused(
        s.agents.update(&eve(), agent("a"), &UNSAID).await,
        "403 Only the owner of agent 'a' (or a super admin) may change it",
    );
    assert_refused(s.agents.create(&eve(), agent("a"), &UNSAID).await, "403 Only the owner");
    assert_refused(
        s.agents.delete(&eve(), "a").await,
        "403 Only the owner of agent 'a' (or a super admin) may delete it",
    );
    for saved in [
        s.agents.update(&super_admin("sue"), agent("a"), &UNSAID).await.unwrap(),
        s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap(),
        s.agents.update(&Caller::System, agent("a"), &UNSAID).await.unwrap(),
    ] {
        assert_eq!((&saved.ownership, saved.created_at), (&first.ownership, first.created_at));
    }
    s.agents.delete(&ann(), "a").await.unwrap();
    assert!(s.agents.find(&ann(), "a").await.unwrap().is_none());
}

#[tokio::test]
async fn hiding_what_nobody_owns_claims_it() {
    let s = setup().await;
    s.agents.create(&Caller::System, agent("old"), &UNSAID).await.unwrap();
    let saved = s.agents.update(&eve(), agent("old"), &UNSAID).await.unwrap();
    assert_eq!(saved.ownership.owner_id, None, "editing alone does not");
    let saved = s.agents.update(&eve(), agent("old"), &scope(Private)).await.unwrap();
    assert_eq!(saved.ownership.owner_id.as_deref(), Some("eve"));
}

#[tokio::test]
async fn members_edit_team_workflows_and_only_use_team_agents() {
    let s = setup().await;
    s.workflows.create(&ann(), workflow("w", json!([])), &scope(Team)).await.unwrap();
    s.agents.create(&ann(), agent("a"), &scope(Team)).await.unwrap();
    let saved = s.workflows.update(&bob(), workflow("w", json!([])), &UNSAID).await.unwrap();
    assert_eq!((saved.ownership.owner_id.as_deref(), saved.ownership.team_id.as_deref()), (Some("ann"), Some("red")));
    assert_refused(s.agents.update(&bob(), agent("a"), &UNSAID).await, "403 Only the owner of agent");
    assert_refused(s.workflows.delete(&bob(), "w").await, "403 Only the owner of workflow");
    let rescoped = s.workflows.update(&bob(), workflow("w", json!([])), &scope(Public)).await;
    assert_refused(
        rescoped,
        "403 Only the owner of workflow 'w', an admin of its team, or a super admin may change who",
    );
    // Someone who left the team has left its resources.
    assert!(s.workflows.find(&user("bob"), "w").await.unwrap().is_none());
}

#[tokio::test]
async fn a_team_admin_changes_who_sees_a_definition_and_nothing_else() {
    let s = setup().await;
    let stored = s.agents.create(&ann(), agent("a"), &scope(Team)).await.unwrap();
    let edited = AgentDefinition { name: "other".into(), ..stored.clone() };
    assert_refused(s.agents.update(&lead(), edited, &scope(Public)).await, "403 Only the owner of agent 'a' (or");
    let saved = s.agents.update(&lead(), stored.clone(), &scope(Public)).await.unwrap();
    assert_eq!((saved.ownership.visibility, saved.ownership.owner_id.as_deref()), (Public, Some("ann")));
    // Public now, so no longer the team's.
    assert_refused(s.agents.update(&lead(), stored, &scope(Team)).await, "403");
}

#[tokio::test]
async fn one_shares_with_ones_own_team() {
    let s = setup().await;
    let team = |id: &str| ScopeRequest { visibility: Some(Team), team_id: Some(id.into()) };
    let saved = s.agents.create(&ann(), agent("a"), &team("red")).await.unwrap();
    assert_eq!(saved.ownership.team_id.as_deref(), Some("red"));
    assert_refused(
        s.agents.create(&ann(), agent("b"), &team("blue")).await,
        "403 You can only share with your own team",
    );
    for caller in [user("dan"), api_key()] {
        let created = s.agents.create(&caller, agent("b"), &scope(Team)).await;
        assert_refused(created, "422 You are not in a team, so you cannot share with one");
    }
    let sue = super_admin("sue");
    assert_refused(s.agents.create(&sue, agent("b"), &scope(Team)).await, "422 team_id required");
    assert_refused(s.agents.create(&sue, agent("b"), &team("gone")).await, "422 Team 'gone' not found");
    s.agents.create(&sue, agent("b"), &team("blue")).await.unwrap();
    // Moving on, and leaving the team behind when no longer shared.
    let saved = s.agents.update(&sue, agent("b"), &team("red")).await.unwrap();
    assert_eq!(saved.ownership.team_id.as_deref(), Some("red"));
    let saved = s.agents.update(&sue, agent("b"), &scope(Private)).await.unwrap();
    assert_eq!((saved.ownership.team_id, saved.ownership.owner_id.as_deref()), (None, Some("sue")));
    assert_eq!(s.catalog.shared_with_team("red").await.unwrap(), 1);
}

#[tokio::test]
async fn responses_say_what_the_caller_may_do() {
    let s = setup().await;
    let names = Arc::new([("red".to_owned(), "Red".to_owned())].into());
    let stored = s.agents.create(&ann(), agent("a"), &scope(Team)).await.unwrap();
    let fields = |caller: &Caller| serde_json::to_value(CallerFields::of(caller, stored.standing(), &names)).unwrap();
    let own = json!({"can_edit": true, "team_name": "Red", "granted_access": null, "can_share": true});
    assert_eq!(fields(&ann()), own);
    let other = json!({"can_edit": false, "team_name": "Red", "granted_access": null, "can_share": false});
    assert_eq!(fields(&bob()), other);
    // A kind without grants has no fields about them.
    let ownership = Ownership::default();
    let script = carrier_core::model::Standing {
        kind: ResourceKind::Script,
        ownership: &ownership,
        builtin: false,
        integration: None,
    };
    let fields = serde_json::to_value(CallerFields::of(&ann(), script, &names)).unwrap();
    assert_eq!(fields, json!({"can_edit": true, "team_name": null}));
}

#[test]
fn a_scope_is_read_from_a_body() {
    let read = |body: Value| ScopeRequest::from_body(body.as_object().unwrap());
    assert_eq!(read(json!({})).unwrap(), UNSAID);
    assert_eq!(read(json!({"visibility": null, "team_id": null})).unwrap(), UNSAID);
    let expected = ScopeRequest { visibility: Some(Team), team_id: Some("t".into()) };
    assert_eq!(read(json!({"visibility": "team", "team_id": "t"})).unwrap(), expected);
    assert!(read(json!({"visibility": "secret"})).is_err() && read(json!({"team_id": 5})).is_err());
}

#[tokio::test]
async fn carriers_own_and_synced_definitions_cannot_be_changed_or_deleted() {
    let s = setup().await;
    let builtin = AgentDefinition { builtin: true, ..agent("default") };
    let synced = WorkflowDefinition { readonly: true, ..workflow("synced", json!([])) };
    s.agents.create(&Caller::System, builtin, &UNSAID).await.unwrap();
    s.workflows.create(&Caller::System, synced.clone(), &UNSAID).await.unwrap();
    let built_in = "403 Agent 'default' is built into carrier and cannot be changed or deleted";
    for caller in [ann(), api_key(), super_admin("sue")] {
        assert_refused(s.agents.delete(&caller, "default").await, built_in);
        assert_refused(s.agents.update(&caller, agent("default"), &UNSAID).await, built_in);
        assert_refused(s.agents.create(&caller, agent("default"), &UNSAID).await, built_in);
        let read_only = "403 Workflow 'synced' is read-only";
        assert_refused(s.workflows.delete(&caller, "synced").await, read_only);
        assert_refused(s.workflows.update(&caller, workflow("synced", json!([])), &UNSAID).await, read_only);
        assert_refused(s.workflows.update(&caller, synced.clone(), &scope(Private)).await, read_only);
    }
    // Carrier itself syncs them.
    s.workflows.delete(&Caller::System, "synced").await.unwrap();
}

#[tokio::test]
async fn a_save_cannot_claim_what_only_carrier_decides() {
    let s = setup().await;
    s.workflows.create(&ann(), workflow("w", json!([])), &scope(Team)).await.unwrap();
    s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap();
    // It would vanish for its owner.
    let hidden = WorkflowDefinition { integration: Some("github".into()), ..workflow("w", json!([])) };
    // Nobody could edit or delete it any more.
    let frozen = WorkflowDefinition { readonly: true, ..workflow("w", json!([])) };
    for item in [hidden, frozen] {
        let update = s.workflows.update(&bob(), item.clone(), &UNSAID).await;
        assert_refused(update, "403 Only carrier decides whether workflow 'w'");
        let new = WorkflowDefinition { id: "new".into(), ..item };
        assert_refused(s.workflows.create(&api_key(), new, &UNSAID).await, "403 Only carrier decides");
    }
    let builtin = AgentDefinition { builtin: true, ..agent("a") };
    assert_refused(s.agents.update(&ann(), builtin, &UNSAID).await, "403 Only carrier decides");
    // Whoever may configure integrations saves their workflows.
    let own = WorkflowDefinition { integration: Some("github".into()), ..workflow("own", json!([])) };
    s.workflows.create(&super_admin("sue"), own, &UNSAID).await.unwrap();
}

#[tokio::test]
async fn where_a_definition_comes_from_is_not_the_callers_to_say() {
    let s = setup().await;
    let origin =
        |commit: &str| json!({"repo_id": "r", "repo_name": "R", "path": "w.yaml", "commit": commit, "blob": commit});
    let marks = json!({"managed_by": "integration:x", "default_key": "k", "pack_version": "2", "source": origin("c1")});
    let marked = |fields: &Value| -> WorkflowDefinition {
        let mut item = serde_json::to_value(workflow("w", json!([]))).unwrap();
        item.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        serde_json::from_value(item).unwrap()
    };
    let shown = |item: &WorkflowDefinition| {
        let item = serde_json::to_value(item).unwrap();
        let mut shown = json!({});
        for name in ["managed_by", "default_key", "pack_version", "source"] {
            shown[name] = item[name].clone();
        }
        shown
    };
    let none = json!({"managed_by": null, "default_key": null, "pack_version": null, "source": null});

    // A new one, a copy for example, has no origin.
    let copy = WorkflowDefinition { id: "copy".into(), ..marked(&marks) };
    assert_eq!(shown(&s.workflows.create(&ann(), copy, &UNSAID).await.unwrap()), none);

    s.workflows.create(&Caller::System, marked(&marks), &scope(Public)).await.unwrap();
    let stored = shown(&s.workflows.get(&ann(), "w").await.unwrap());
    let forged = json!({
        "managed_by": null, "default_key": "other", "pack_version": "9",
        "source": {"repo_id": "other", "path": "w.yaml", "commit": "c9"},
    });
    for change in [&none, &forged] {
        for caller in [ann(), api_key(), super_admin("sue")] {
            assert_eq!(shown(&s.workflows.update(&caller, marked(change), &UNSAID).await.unwrap()), stored);
            assert_eq!(shown(&s.workflows.create(&caller, marked(change), &UNSAID).await.unwrap()), stored);
        }
    }
    // A newer commit of the same file is a claim too, unless carrier pushed it.
    let pushed = || marked(&json!({"source": origin("c2")}));
    assert_eq!(shown(&s.workflows.update(&ann(), pushed(), &UNSAID).await.unwrap()), stored);
    let read = s.workflows.read(&ann(), "w").await.unwrap();
    let mut change = s.workflows.check_change(&ann(), pushed(), read, &UNSAID).await.unwrap();
    assert_eq!(shown(change.item()), stored);
    change.parts().1.source = pushed().source;
    let saved = s.workflows.store_written_back(change).await.unwrap();
    assert_eq!((&shown(&saved)["source"], &saved.managed_by), (&json!(pushed().source), &Some("integration:x".into())));
    // Carrier itself detaches it.
    assert_eq!(shown(&s.workflows.update(&Caller::System, marked(&none), &UNSAID).await.unwrap()), none);

    let synced: AgentDefinition = serde_json::from_value(json!({"id": "a", "source": origin("c1")})).unwrap();
    s.agents.create(&Caller::System, synced.clone(), &scope(Public)).await.unwrap();
    assert_eq!(s.agents.update(&ann(), agent("a"), &UNSAID).await.unwrap().source, synced.source);
}

/// Its integration steps may be edited out; it still acts with its rights.
#[tokio::test]
async fn an_integrations_workflow_stays_one() {
    let s = setup().await;
    let own = WorkflowDefinition { integration: Some("github".into()), ..workflow("w", json!([])) };
    s.workflows.create(&Caller::System, own, &UNSAID).await.unwrap();
    let saved = s.workflows.update(&super_admin("sue"), workflow("w", json!([])), &UNSAID).await.unwrap();
    assert_eq!(saved.integration.as_deref(), Some("github"));
}

/// The form of a team admin does not send the marks back; that is no change.
#[tokio::test]
async fn a_team_admin_may_share_a_synced_definition() {
    let s = setup().await;
    let source = json!({"repo_id": "r", "path": "a.yaml", "commit": "c"});
    let stored = AgentDefinition { source: serde_json::from_value(source).unwrap(), ..agent("a") };
    let red = ScopeRequest { visibility: Some(Team), team_id: Some("red".into()) };
    s.agents.create(&Caller::System, stored, &red).await.unwrap();
    let saved = s.agents.update(&lead(), agent("a"), &scope(Public)).await.unwrap();
    assert!(saved.source.is_some() && saved.ownership.visibility == Public);
}
