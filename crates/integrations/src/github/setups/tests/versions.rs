//! Workflows that an earlier version of carrier installed.

use super::*;

/// What is installed of a workflow goes back to `text`, with `changes`.
async fn put_back(world: &World, id: &str, text: &str, changes: Value) {
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = world.store.repository();
    let mut stored = json!(workflows.get(id).await.unwrap().unwrap());
    let earlier: Value = serde_norway::from_str(text).unwrap();
    for key in ["steps", "on_finish", "description", "pack_version"] {
        stored[key] = earlier[key].clone();
    }
    workflows.put(&serde_json::from_value(with(stored, changes)).unwrap()).await.unwrap();
}

/// What the first version shipped of `fix-pull-requests` does not know updates
/// of forks: it is replaced, or its owner is asked.
#[tokio::test]
async fn the_first_version_of_the_workflow_that_fixes_is_replaced() {
    let world = World::new().await;
    world.fork(&[CI], json!({}));
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = world.store.repository();
    let install_first = async |text: &str, changes: Value| {
        world.apply(&["autofix"], false).await.unwrap();
        put_back(&world, "github-fix-pull-requests", text, changes).await;
    };
    install_first(EARLIER[0], json!({"description": "ours"})).await;
    let refused = world.apply_forks(json!({})).await;
    assert!(matches!(&refused, Err(Error::Conflict(why)) if why.contains("needs version 2")), "{refused:?}");
    assert!(workflows.get("github-update-forks").await.unwrap().is_none());

    // Two texts were shipped as version 1. Later ones are good enough for the setup, and the
    // current version starts other agents: they stay until somebody recreates the workflow.
    for text in EARLIER.into_iter().filter(|text| text.contains("\nid: fix-pull-requests\n")) {
        install_first(text, json!({})).await;
        let before = workflows.get("github-fix-pull-requests").await.unwrap().unwrap();
        world.apply_forks(json!({})).await.unwrap();
        let after = workflows.get("github-fix-pull-requests").await.unwrap().unwrap();
        if before.pack_version.as_deref() == Some("1") {
            let has = |id: &&str| after.steps.iter().any(|step| step.id == **id);
            assert!(["forward", "fix_base", "approved"].iter().all(has));
            assert_eq!(after.pack_version.as_deref(), Some("8"));
        } else {
            assert_eq!(after, before);
        }
    }
    world.service.recreate(&Caller::System, "github", None).await.unwrap();
    let recreated = workflows.get("github-fix-pull-requests").await.unwrap().unwrap();
    assert_eq!(recreated.pack_version.as_deref(), Some("8"));
}

/// The bug spotter gets the change in its prompt only in a workflow that is
/// recreated, and then the same agents work.
#[tokio::test]
async fn an_installed_review_reads_the_change_itself_until_it_is_recreated() {
    let world = World::new().await;
    world.apply(&["review"], false).await.unwrap();
    let third =
        EARLIER.into_iter().find(|text| text.contains("\ndefault_key: review-pull-requests\npack_version: \"3\""));
    put_back(&world, "github-review-pull-requests", third.unwrap(), json!({})).await;
    world.service.seed().await;
    world.apply(&["review"], false).await.unwrap();
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = world.store.repository();
    let installed = async || workflows.get("github-review-pull-requests").await.unwrap().unwrap();
    assert_eq!(installed().await.pack_version.as_deref(), Some("3"));
    world.service.recreate(&Caller::System, "github", None).await.unwrap();
    let recreated = installed().await;
    assert_eq!(recreated.pack_version.as_deref(), Some("4"));
    assert!(recreated.steps.iter().any(|step| step.kind == "git"));
}

/// A second reviewer costs tokens, so nobody gets one unasked.
#[tokio::test]
async fn an_installed_review_keeps_its_one_reviewer_until_it_is_recreated() {
    let world = World::new().await;
    world.apply(&["review"], false).await.unwrap();
    let second =
        EARLIER.into_iter().find(|text| text.contains("\ndefault_key: review-pull-requests\npack_version: \"2\""));
    put_back(&world, "github-review-pull-requests", second.unwrap(), json!({})).await;
    let agents: Arc<dyn Repository<AgentDefinition>> = world.store.repository();
    let reviewer: AgentDefinition = serde_norway::from_str(AGENTS[1]).unwrap();
    let reviewer = AgentDefinition { managed_by: Some("integration:github".into()), ..reviewer };
    agents.put(&reviewer).await.unwrap();
    // The first start lets the workflow use its agent; no later one changes anything.
    world.service.seed().await;
    let reviewer = agents.get("github-reviewer").await.unwrap().unwrap();

    let working = async || -> Vec<String> {
        let view = world.look(json!({})).await;
        assert!(view.setups[0].installed);
        view.setups[0].agents.iter().filter_map(|place| place.agent_id.clone()).collect()
    };
    world.service.seed().await;
    world.apply(&["review"], false).await.unwrap();
    assert_eq!(working().await, ["github-reviewer"]);
    world.service.recreate(&Caller::System, "github", None).await.unwrap();
    assert_eq!(working().await, ["carrier-validator", "carrier-bug-spotter"]);
    assert_eq!(agents.get("github-reviewer").await.unwrap().unwrap(), reviewer);
}
