//! A base branch that moves on while agents work in
//! `packs/github/fix-pull-requests.yaml`.

use super::*;

/// Pull request 7 is in conflict with `staging` from the beginning.
async fn conflicting(workflow: &'static str) -> World {
    let world = World { workflow, ..World::new(green()).await };
    world.hub.head("abc123", json!(false));
    world.hub.compared("tip", "abc123", 1);
    world
}

/// The coder solved the conflict with `before`. Then `staging` moved to `tip`,
/// which conflicts with the new head `sha`.
fn moved(hub: &Hub, before: &str, sha: &str, tip: &str) {
    hub.head(sha, json!(false));
    hub.checks(sha, green());
    hub.checks(tip, green());
    hub.files(sha, &[("a", FILE, "2\n")]);
    hub.files(tip, &[("a", FILE, "4\n")]);
    hub.compared(before, sha, 0);
    hub.compared(tip, sha, 1);
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
}

/// The validator turned it down until nobody was allowed to try again.
fn turned_down(head: &str) -> Result<Object, NodeError> {
    let mut result = answer(false, json!({"coder": coder(Some(head)), "qa": qa("fail")}))?;
    result["work"]["explanation"] = json!("The branch conflicts with staging.");
    Ok(result)
}

#[tokio::test]
async fn work_that_the_base_branch_overtook_begins_again() {
    for workflow in broken_base::all_workflows() {
        let world = conflicting(workflow).await;
        world.visit("repair", |hub| {
            moved(hub, "tip", "first", "tip2");
            turned_down("first")
        });
        world.visit("repair", |hub| {
            pushed(hub, "second");
            hub.compared("tip2", "second", 0);
            answer(true, json!({"coder": coder(Some("second")), "qa": qa("pass")}))
        });
        assert_eq!(world.run().await.status, RunStatus::Completed);
        assert_eq!((world.labels().await, world.comments().await), (vec!["carrier-approved".to_owned()], vec![]));
    }
}

#[tokio::test]
async fn a_base_branch_that_never_rests_ends_with_a_person_and_not_with_a_failure() {
    let world = conflicting(EXAMPLE).await;
    for (n, before) in ["tip", "tip1", "tip2"].into_iter().enumerate() {
        world.visit("repair", move |hub| {
            let head = format!("head{}", n + 1);
            moved(hub, before, &head, &format!("tip{}", n + 1));
            turned_down(&head)
        });
    }
    assert_eq!(world.run().await.status, RunStatus::Completed);
    world.asked("The branch conflicts with staging.").await;
    assert!(world.comments().await[0].contains("staging moved on during the work"));
}

/// Rounds that something else used up are missing here: it asks, too.
#[tokio::test]
async fn it_never_runs_into_the_limit_of_the_sync() {
    let world = World::new(green()).await;
    for head in ["one", "two"] {
        world.visit("validate", move |hub| {
            pushed(hub, head);
            answer(true, json!({"qa": qa("pass")}))
        });
    }
    world.visit("validate", |hub| {
        moved(hub, "tip", "two", "tip2");
        answer(false, json!({"qa": qa("unclear")}))
    });
    assert_eq!(world.run().await.status, RunStatus::Completed);
    world.asked("Which version do you want?").await;
}

#[tokio::test]
async fn what_the_base_branch_did_not_cause_is_for_a_person_at_once() {
    // It moved, and nothing is wrong with that.
    let world = World::new(green()).await;
    world.visit("validate", |hub| {
        moved(hub, "tip", "abc123", "tip2");
        hub.head("abc123", json!(true));
        answer(false, json!({"qa": qa("unclear")}))
    });
    world.run().await;
    world.asked("Which version do you want?").await;

    // The conflict was there before, and the coder did not solve it.
    let world = conflicting(EXAMPLE).await;
    world.visit("repair", |_| turned_down("abc123"));
    world.run().await;
    world.asked("The branch conflicts with staging.").await;
}

#[tokio::test]
async fn the_token_budget_is_the_limit_of_all_tries() {
    let world = conflicting(EXAMPLE).await;
    world.visit("repair", |hub| {
        moved(hub, "tip", "first", "tip2");
        let mut result = turned_down("first")?;
        result["work"]["budget_exceeded"] = json!(true);
        Ok(result)
    });
    world.run().await;
    world.asked("The branch conflicts with staging.").await;
}
