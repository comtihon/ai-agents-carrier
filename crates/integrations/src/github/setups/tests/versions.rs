//! Workflows that an earlier version of carrier installed.

use super::*;

/// What the first version shipped of `fix-pull-requests` does not know updates
/// of forks: it is replaced, or its owner is asked.
#[tokio::test]
async fn the_first_version_of_the_workflow_that_fixes_is_replaced() {
    let world = World::new().await;
    world.fork(&[CI], json!({}));
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = world.store.repository();
    let install_first = async |text: &str, changes: Value| {
        world.apply(&["autofix"], false).await.unwrap();
        let mut stored = json!(workflows.get("github-fix-pull-requests").await.unwrap().unwrap());
        let first: Value = serde_norway::from_str(text).unwrap();
        for key in ["steps", "on_finish", "description", "pack_version"] {
            stored[key] = first[key].clone();
        }
        workflows.put(&serde_json::from_value(with(stored, changes)).unwrap()).await.unwrap();
    };
    install_first(EARLIER[0], json!({"description": "ours"})).await;
    let refused = world.apply_forks(json!({})).await;
    assert!(matches!(&refused, Err(Error::Conflict(why)) if why.contains("needs version 4")), "{refused:?}");
    assert!(workflows.get("github-update-forks").await.unwrap().is_none());

    // Two texts were shipped as version 1, and version 2 does not know what to
    // do about a broken base branch.
    for text in EARLIER {
        install_first(text, json!({})).await;
        world.apply_forks(json!({})).await.unwrap();
        let steps = workflows.get("github-fix-pull-requests").await.unwrap().unwrap().steps;
        assert!(["forward", "fix_base", "approved"].iter().all(|id| steps.iter().any(|step| step.id == *id)));
    }
}
