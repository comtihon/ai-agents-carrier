//! What makes an approval worth something: it is about one commit, and the
//! agents that wrote the commit cannot give it.

use super::*;

/// Between the last look and the label.
#[tokio::test]
async fn a_push_or_a_new_base_branch_at_the_last_moment_is_not_approved() {
    let release = format!("DELETE {REPO}/issues/7/labels/carrier%2Dfixing");
    // Somebody pushed: it passes QA again, and that head is approved.
    let world = World::new(green()).await;
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let mut pr = pull();
    pr["head"]["sha"] = json!("late");
    world.hub.compared("tip", "late", 0);
    world.hub.checks("late", green());
    world.hub.commit("late", "Add something");
    world.hub.api.when(&release, &format!("GET {REPO}/pulls/7"), 200, pr);
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    world.run().await;
    assert_eq!(world.records().await, ["<!-- carrier:approved head=late base=staging -->"]);

    // Somebody chose another base branch: a person decides.
    let world = World::new(green()).await;
    world.visit("validate", |_| answer(true, json!({"qa": qa("pass")})));
    let mut pr = pull();
    pr["base"]["ref"] = json!("release");
    world.hub.api.when(&release, &format!("GET {REPO}/pulls/7"), 200, pr);
    world.run().await;
    assert!(world.records().await.is_empty());
    world.asked("the base branch is release now, not 'staging'").await;
}
