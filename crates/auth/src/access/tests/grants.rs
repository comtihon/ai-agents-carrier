use super::*;
use GrantAccess::{Read, ReadWrite};
use GranteeType::{User, Workflow};
use Visibility::{Public, Team};

#[tokio::test]
async fn a_user_grant_opens_a_source_for_private_use() {
    let s = setup().await;
    s.sources.create(&ann(), source("ds"), &UNSAID).await.unwrap();
    let grant = s.sources.grant(&ann(), "ds", &to(User, " eve ", Read)).await.unwrap();
    assert_eq!((grant.id.len(), grant.grantee_id.as_str()), (12, "eve"));
    assert_eq!((grant.granted_by.as_deref(), grant.granted_by_name.as_deref()), (Some("ann"), Some("ANN")));
    assert!(s.sources.find(&eve(), "ds").await.unwrap().is_some());
    assert!(s.sources.find(&bob(), "ds").await.unwrap().is_none());

    s.workflows.create(&eve(), workflow("w", calls("ds", "list")), &UNSAID).await.unwrap();
    let writes = s.workflows.create(&eve(), workflow("w", calls("ds", "add")), &UNSAID).await;
    assert_refused(writes, "422 Operation 'add' of data source 'ds' writes, and only read access to it was granted");
    let shared = s.workflows.create(&eve(), workflow("t", calls("ds", "list")), &scope(Team)).await;
    assert_refused(shared, "422 A team workflow cannot use private data source 'ds'.");

    // The same grantee again: another access, the same grant.
    let changed = s.sources.grant(&ann(), "ds", &to(User, "eve", ReadWrite)).await.unwrap();
    assert_eq!(changed.id, grant.id);
    assert_eq!(s.sources.grants(&ann(), "ds").await.unwrap().len(), 1);
    s.workflows.create(&eve(), workflow("w", calls("ds", "add")), &UNSAID).await.unwrap();

    for refused in [
        s.sources.update(&eve(), source("ds"), &UNSAID).await.map(drop),
        s.sources.delete(&eve(), "ds").await,
        s.sources.grant(&eve(), "ds", &to(User, "bob", Read)).await.map(drop),
        s.sources.grants(&eve(), "ds").await.map(drop),
    ] {
        assert_refused(refused, "403 Only the owner of data source 'ds'");
    }
    // A save does not touch them.
    s.sources.update(&ann(), source("ds"), &UNSAID).await.unwrap();
    assert!(s.sources.find_grant(&ann(), "ds", User, "eve").await.unwrap().is_some());

    assert_eq!(s.sources.revoke(&ann(), "ds", &grant.id).await.unwrap().id, grant.id);
    assert!(s.sources.find(&eve(), "ds").await.unwrap().is_none());
    assert_refused(s.sources.revoke(&ann(), "ds", &grant.id).await, "404 Grant '");
}

#[tokio::test]
async fn only_who_needs_a_grant_gets_one() {
    let s = setup().await;
    s.sources.create(&ann(), source("private"), &UNSAID).await.unwrap();
    s.sources.create(&ann(), source("team"), &scope(Team)).await.unwrap();
    s.sources.create(&ann(), source("public"), &scope(Public)).await.unwrap();
    s.workflows.create(&ann(), workflow("own", json!([])), &UNSAID).await.unwrap();
    for (id, request, refusal) in [
        ("private", to(User, "", Read), "422 Say who to grant access to"),
        ("private", to(User, "ann", Read), "409 The owner already has full access"),
        ("private", to(User, "nobody", Read), "422 User 'nobody' not found"),
        ("team", to(User, "bob", Read), "409 User 'bob' is in its team and can already use it"),
        ("public", to(User, "eve", Read), "409 A public data source is open to everyone; it needs no grants"),
        ("private", to(Workflow, "gone", Read), "422 Workflow 'gone' not found"),
        ("private", to(Workflow, "own", Read), "409 Workflow 'own' can already use this data source"),
        ("gone", to(User, "eve", Read), "404 Data source 'gone' not found"),
    ] {
        assert_refused(s.sources.grant(&ann(), id, &request).await, refusal);
    }
    // An admin of the team decides who else gets in; a member does not.
    s.sources.grant(&lead(), "team", &to(User, "eve", Read)).await.unwrap();
    let member = s.sources.grant(&bob(), "team", &to(User, "dan", Read)).await;
    assert_refused(
        member,
        "403 Only the owner of data source 'team', an admin of its team, or a super admin may share it",
    );
}

#[tokio::test]
async fn a_workflow_grant_counts_in_that_workflow_only() {
    let s = setup().await;
    s.sources.create(&ann(), source("ds"), &UNSAID).await.unwrap();
    s.workflows.create(&eve(), workflow("w", json!([])), &scope(Team)).await.unwrap();
    let grant = s.sources.grant(&ann(), "ds", &to(Workflow, "w", Read)).await.unwrap();
    assert_eq!(grant.grantee_name, None, "ann cannot see the workflow");
    s.workflows.update(&eve(), workflow("w", calls("ds", "list")), &UNSAID).await.unwrap();
    assert_refused(s.workflows.update(&eve(), workflow("w", calls("ds", "add")), &UNSAID).await, "422 Operation 'add'");
    let other = s.workflows.create(&eve(), workflow("x", calls("ds", "list")), &UNSAID).await;
    assert_refused(other, "422 Data source 'ds' not found");

    assert!(s.sources.find(&eve(), "ds").await.unwrap().is_none());
    assert!(s.sources.find_for_workflow(&eve(), "w", "ds").await.unwrap().is_some());
    assert!(s.sources.find_for_workflow(&eve(), "x", "ds").await.unwrap().is_none());
    assert_eq!(s.sources.granted_to_workflow(&eve(), "w").await.unwrap().len(), 1);
    assert!(s.sources.granted_to_workflow(&ann(), "w").await.unwrap().is_empty(), "ann sees it anyway");
}

#[tokio::test]
async fn use_is_checked_again_when_a_workflow_runs() {
    let s = setup().await;
    s.sources.create(&ann(), source("ds"), &UNSAID).await.unwrap();
    s.workflows.create(&eve(), workflow("w", json!([])), &UNSAID).await.unwrap();
    let grant = s.sources.grant(&ann(), "ds", &to(Workflow, "w", Read)).await.unwrap();
    let running = s.catalog.get(ResourceKind::Workflow, "w").await.unwrap().unwrap();
    let kind = ResourceKind::DataSource;
    let check = |caller: Caller, id: &'static str, operation: &'static str| {
        let (catalog, running) = (&s.catalog, &running);
        async move { catalog.check_use(&caller, running, kind, id, Some(operation)).await }
    };
    for caller in [eve(), Caller::System] {
        check(caller.clone(), "ds", "list").await.unwrap();
        assert_refused(check(caller.clone(), "ds", "add").await, "403 Operation 'add' of data source 'ds' writes");
        assert_refused(check(caller, "gone", "list").await, "404 Data source 'gone' not found");
    }
    s.sources.revoke(&ann(), "ds", &grant.id).await.unwrap();
    assert_refused(check(eve(), "ds", "list").await, "404 Data source 'ds' not found");
    assert_refused(check(Caller::System, "ds", "list").await, "403 This workflow cannot use data source 'ds'");

    // The deployment's own workflows use whatever they name.
    let own = Resource::of(&workflow("file", json!([])));
    s.catalog.check_use(&Caller::System, &own, kind, "ds", Some("add")).await.unwrap();
}

#[tokio::test]
async fn grants_on_agents_and_workflows() {
    let s = setup().await;
    s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap();
    s.workflows.create(&ann(), workflow("callee", json!([])), &UNSAID).await.unwrap();
    s.workflows.create(&eve(), workflow("caller", json!([])), &UNSAID).await.unwrap();

    s.agents.grant(&ann(), "a", &to(User, "eve", Read)).await.unwrap();
    assert_refused(s.agents.update(&eve(), agent("a"), &UNSAID).await, "403 Only the owner of agent");
    s.agents.grant(&ann(), "a", &to(User, "eve", ReadWrite)).await.unwrap();
    s.agents.update(&eve(), agent("a"), &UNSAID).await.unwrap();
    assert_refused(s.agents.delete(&eve(), "a").await, "403");
    assert_refused(s.agents.update(&eve(), agent("a"), &scope(Public)).await, "403 Only the owner of agent 'a', an");

    let edit = s.agents.grant(&ann(), "a", &to(Workflow, "caller", ReadWrite)).await;
    assert_refused(
        edit,
        "422 A workflow can only use a agent (access 'read'); grant read_write to a user to let them edit",
    );
    let itself = s.workflows.grant(&ann(), "callee", &to(Workflow, "callee", Read)).await;
    assert_refused(itself, "409 A workflow can always use itself");
    s.workflows.grant(&ann(), "callee", &to(Workflow, "caller", Read)).await.unwrap();
    s.workflows.update(&eve(), workflow("caller", runs("callee")), &UNSAID).await.unwrap();
}

#[tokio::test]
async fn a_deleted_workflow_takes_its_grants_along() {
    let s = setup().await;
    s.sources.create(&ann(), source("ds"), &UNSAID).await.unwrap();
    s.agents.create(&ann(), agent("a"), &UNSAID).await.unwrap();
    s.workflows.create(&eve(), workflow("w", json!([])), &UNSAID).await.unwrap();
    s.sources.grant(&ann(), "ds", &to(Workflow, "w", Read)).await.unwrap();
    s.sources.grant(&ann(), "ds", &to(User, "eve", Read)).await.unwrap();
    s.agents.grant(&ann(), "a", &to(Workflow, "w", Read)).await.unwrap();
    s.workflows.delete(&eve(), "w").await.unwrap();
    assert!(s.agents.grants(&ann(), "a").await.unwrap().is_empty());
    assert_eq!(s.sources.grants(&ann(), "ds").await.unwrap().len(), 1);
}

#[tokio::test]
async fn candidates_are_those_a_grant_would_help() {
    let s = setup().await;
    s.sources.create(&ann(), source("ds"), &scope(Team)).await.unwrap();
    s.workflows.create(&ann(), workflow("covered", json!([])), &UNSAID).await.unwrap();
    s.workflows.create(&ann(), workflow("open", json!([])), &scope(Public)).await.unwrap();
    s.workflows.create(&eve(), workflow("hidden", json!([])), &UNSAID).await.unwrap();
    let mut file = workflow("file", json!([]));
    file.readonly = true;
    s.store.repository::<WorkflowDefinition>().put(&file).await.unwrap();
    let found = serde_json::to_value(s.sources.grant_candidates(&ann(), "ds").await.unwrap()).unwrap();
    let expected = json!({
        "users": [{"id": "dan", "name": null, "email": null}, {"id": "eve", "name": null, "email": null}],
        "workflows": [{"id": "open", "name": "open", "owner_name": "ANN", "visibility": "public"}],
    });
    assert_eq!(found, expected);
    assert_refused(s.sources.grant_candidates(&bob(), "ds").await, "403");
}
