use super::*;
use Visibility::{Private, Public, Team};

#[tokio::test]
async fn a_workflow_uses_what_is_as_visible_as_itself() {
    let s = setup().await;
    let sue = super_admin("sue");
    let blue = ScopeRequest { visibility: Some(Team), team_id: Some("blue".into()) };
    s.agents.create(&ann(), agent("private"), &UNSAID).await.unwrap();
    s.agents.create(&ann(), agent("team"), &scope(Team)).await.unwrap();
    s.agents.create(&ann(), agent("public"), &scope(Public)).await.unwrap();
    s.agents.create(&sue, agent("blue"), &blue).await.unwrap();
    for (caller, uses, visibility, refusal) in [
        (ann(), "public", Public, None),
        (ann(), "private", Private, None),
        (ann(), "team", Private, None),
        (ann(), "team", Team, None),
        (ann(), "public", Team, None),
        (ann(), "nothing", Public, None),
        (
            ann(),
            "private",
            Public,
            Some("422 A public workflow cannot use private agent 'private'. Widen the agent, or"),
        ),
        (ann(), "team", Public, Some("422 A public workflow cannot use team agent 'team'.")),
        (ann(), "private", Team, Some("422 A team workflow cannot use private agent 'private'.")),
        (ann(), "blue", Private, Some("422 Agent 'blue' not found")),
        (eve(), "private", Private, Some("422 Agent 'private' not found")),
        // The rules bind super admins too: others will run it.
        (
            sue.clone(),
            "private",
            Private,
            Some("422 This workflow cannot use agent 'private': it is private to another"),
        ),
        (
            sue.clone(),
            "blue",
            Private,
            Some("422 This workflow cannot use agent 'blue': it belongs to a team its owner"),
        ),
        (sue, "team", Public, Some("422 A public workflow cannot use team agent")),
    ] {
        let saved = s.workflows.create(&caller, workflow("w", uses_agent(uses)), &scope(visibility)).await;
        match refusal {
            None => {
                saved.unwrap();
                s.workflows.delete(&caller, "w").await.unwrap();
            }
            Some(refusal) => assert_refused(saved, refusal),
        }
    }
    let red = ScopeRequest { visibility: Some(Team), team_id: Some("red".into()) };
    let saved = s.workflows.create(&super_admin("sue"), workflow("w", uses_agent("blue")), &red).await;
    assert_refused(saved, "422 This workflow cannot use agent 'blue': it belongs to another team.");
}

#[tokio::test]
async fn references_of_agents_nested_parts_and_on_finish_count() {
    let s = setup().await;
    s.sources.create(&ann(), source("ds"), &UNSAID).await.unwrap();
    let addon = json!([{"type": "datasource", "source_id": "ds", "allowed_operations": ["list"]}]);
    let with_addon: AgentDefinition = serde_json::from_value(json!({"id": "a", "name": "a", "addons": addon})).unwrap();
    let saved = s.agents.create(&ann(), with_addon.clone(), &scope(Public)).await;
    assert_refused(saved, "422 A public agent cannot use private data source 'ds'.");
    s.agents.create(&ann(), with_addon, &UNSAID).await.unwrap();

    let part = json!([{"id": "p", "type": "data_source", "source": "ds", "operation": "list"}]);
    let nested = json!([{"id": "c", "type": "combined_datasource", "parts": [
        {"id": "q", "type": "combined_datasource", "parts": part}]}]);
    let saved = s.workflows.create(&ann(), workflow("w", nested), &scope(Public)).await;
    assert_refused(saved, "422 A public workflow cannot use private data source 'ds'.");
    let mut finishing = workflow("w", json!([]));
    finishing.on_finish = serde_json::from_value(calls("ds", "list")).unwrap();
    assert_refused(s.workflows.create(&ann(), finishing, &scope(Public)).await, "422 A public workflow cannot use");
}

#[tokio::test]
async fn what_something_wider_uses_cannot_be_narrowed() {
    let s = setup().await;
    s.agents.create(&ann(), agent("a"), &scope(Public)).await.unwrap();
    s.workflows.create(&ann(), workflow("own", uses_agent("a")), &UNSAID).await.unwrap();
    s.agents.update(&ann(), agent("a"), &scope(Private)).await.unwrap();
    s.agents.update(&ann(), agent("a"), &scope(Public)).await.unwrap();

    s.workflows.create(&bob(), workflow("bobs", uses_agent("a")), &UNSAID).await.unwrap();
    let refused = s.agents.update(&ann(), agent("a"), &scope(Private)).await;
    assert_refused(refused, "409 Cannot make agent 'a' private: a workflow you cannot see uses it.");
    // Bob is in the team.
    s.agents.update(&ann(), agent("a"), &scope(Team)).await.unwrap();
    s.agents.update(&ann(), agent("a"), &scope(Public)).await.unwrap();
    s.workflows.create(&eve(), workflow("open", uses_agent("a")), &scope(Public)).await.unwrap();
    let refused = s.agents.update(&ann(), agent("a"), &scope(Team)).await;
    assert_refused(refused, "409 Cannot make agent 'a' team: ");
    s.workflows.delete(&bob(), "bobs").await.unwrap();
    let refused = s.agents.update(&ann(), agent("a"), &scope(Private)).await;
    assert_refused(refused, "409 Cannot make agent 'a' private: public workflow 'open' uses it.");
}

#[tokio::test]
async fn an_editor_keeps_references_they_cannot_see() {
    let s = setup().await;
    s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap();
    s.workflows.create(&ann(), workflow("w", uses_agent("a")), &UNSAID).await.unwrap();
    let edit = to(GranteeType::User, "eve", GrantAccess::ReadWrite);
    s.workflows.grant(&ann(), "w", &edit).await.unwrap();
    s.workflows.update(&eve(), workflow("w", uses_agent("a")), &UNSAID).await.unwrap();
    s.agents.create(&ann(), agent("other"), &UNSAID).await.unwrap();
    let saved = s.workflows.update(&eve(), workflow("w", uses_agent("other")), &UNSAID).await;
    assert_refused(saved, "422 Agent 'other' not found");
}

#[tokio::test]
async fn the_system_saves_unchecked() {
    let s = setup().await;
    s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap();
    s.workflows.create(&Caller::System, workflow("w", uses_agent("a")), &UNSAID).await.unwrap();
}

/// What an integration ships is stored as private, and only administrators see
/// it, whoever owns it.
#[tokio::test]
async fn an_integrations_agent_is_for_its_administrators() {
    let s = setup().await;
    let shipped = |id: &str| AgentDefinition { managed_by: Some("integration:hub".into()), ..agent(id) };
    for (id, owner, visibility) in [("anns", "ann", Private), ("open", "ann", Public), ("sues", "sue", Private)] {
        let mut item = shipped(id);
        (item.ownership.owner_id, item.ownership.visibility) = (Some(owner.into()), visibility);
        s.store.repository().put(&item).await.unwrap();
        for caller in [ann(), bob(), api_key()] {
            assert_refused(s.agents.get(&caller, id).await, "404 ");
            assert_refused(s.agents.delete(&caller, id).await, "404 ");
        }
        s.agents.get(&super_admin("sue"), id).await.unwrap();
        let uses = workflow("w", uses_agent(id));
        assert_refused(s.workflows.create(&ann(), uses, &scope(Private)).await, "422 ");
    }
    // An administrator's own workflow uses their private one; it stays the integration's.
    let sue = super_admin("sue");
    let uses = workflow("w", uses_agent("sues"));
    assert_refused(s.workflows.create(&sue, uses.clone(), &scope(Public)).await, "422 ");
    s.workflows.create(&sue, uses, &scope(Private)).await.unwrap();
    let edited = AgentDefinition { name: "Mine".into(), ..agent("sues") };
    let edited = s.agents.update(&sue, edited, &UNSAID).await.unwrap();
    assert_eq!((edited.name.as_str(), edited.managed_by.as_deref()), ("Mine", Some("integration:hub")));
    assert_refused(s.agents.get(&ann(), "sues").await, "404 ");
}

/// Such as a runtime pool: with an owner in the team, what is private uses
/// what the team shares.
#[tokio::test]
async fn an_integrations_agent_uses_what_its_owners_team_has() {
    let s = setup().await;
    s.sources.create(&ann(), source("reds"), &scope(Team)).await.unwrap();
    let sue = super_admin("sue");
    for (owner, visibility, expected) in [
        ("ann", Private, None),
        ("ann", Public, Some("422 A public agent cannot use team data source 'reds'")),
        ("eve", Private, Some("422 This agent cannot use data source 'reds'")),
    ] {
        let mut item = AgentDefinition { managed_by: Some("integration:hub".into()), ..agent("shipped") };
        (item.ownership.owner_id, item.ownership.visibility) = (Some(owner.into()), visibility);
        s.store.repository().put(&item).await.unwrap();
        let addon = json!([{"type": "datasource", "source_id": "reds"}]);
        item.addons = serde_json::from_value(addon).unwrap();
        let saved = s.agents.update(&sue, item, &UNSAID).await;
        match expected {
            None => drop(saved.unwrap()),
            Some(expected) => assert_refused(saved, expected),
        }
    }
}
