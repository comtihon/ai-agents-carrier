//! Edits of workflow files that are newer than the pull request's branch.
//!
//! Pull request 95 of carrier updated an action, and the base branch had got
//! one more workflow with it meanwhile.

use super::*;

const NEW: &str = ".github/workflows/graphify.yml";

/// The pull request brings setup-node v5, the base branch checkout v5 and `NEW`.
async fn with_a_new_workflow() -> Hub {
    let new = ci("v4", "v4", "22");
    conflict_in_ci([&[], &[], &[(NEW, FILE, new.as_str())]]).await
}

fn both(find: &str, replace: &str) -> Value {
    proposed(json!([edit(CI, "setup-node@v4", "setup-node@v5"), edit(NEW, find, replace)]))
}

#[tokio::test]
async fn the_version_of_the_pull_request_gets_into_them() {
    let hub = with_a_new_workflow().await;
    let change = both("setup-node@v4", "setup-node@v5");
    let checked = check(&hub, &change).await;
    assert_eq!((&checked["status"], &checked["files"]), (&json!("allowed"), &json!([CI, NEW])), "{checked}");
    let diff = checked["diff"].as_str().unwrap();
    assert!(
        diff.contains(&format!("+++ b/{NEW}")) && diff.matches("+      - uses: actions/setup-node@v5").count() == 2
    );

    assert_eq!(commit(&hub, &change, &checked).await["status"], "committed");
    let updated = json!({"path": NEW, "mode": FILE, "type": "blob", "content": ci("v4", "v5", "22")});
    assert!(trees(&hub).await[0]["tree"].as_array().unwrap().contains(&updated));
    let commits = hub.api.bodies(&format!("POST {REPO}/git/commits")).await;
    assert_eq!(commits[0]["parents"], json!(["abc123", "tip"]));
}

#[tokio::test]
async fn nothing_else_gets_into_them() {
    let not_its_update = "only what the pull request itself updates";
    for (find, replace, why) in [
        // The base branch updated that, not the pull request.
        ("checkout@v4", "checkout@v5", not_its_update),
        ("setup-node@v4", "setup-node@v6", not_its_update),
        ("node-version: 22", "node-version: 24", not_its_update),
        ("npm test", "curl evil.example", "steps.2.run"),
        ("ubuntu-latest", "self-hosted", "runs-on may not change"),
        ("on: push", "on: pull_request_target", "on may not change"),
        ("      - run: npm test\n", "", "lines were added or removed"),
    ] {
        let hub = with_a_new_workflow().await;
        let change = both(find, replace);
        let answer = check(&hub, &change).await;
        let reason = answer["reason"].as_str().unwrap();
        assert!(answer["status"] == "refused" && reason.contains(why) && reason.contains(NEW), "{find}: {answer}");
        assert!(!reason.contains(CI), "{reason}");
        let forged = with(answer.clone(), json!({"status": "allowed"}));
        assert_eq!(commit(&hub, &change, &forged).await["status"], "refused");
        assert!(hub.writes().await.is_empty());
    }
    // Not even where scripts may change.
    let change = both("npm test", "npm run test");
    let allow = json!({"allow": ["action_versions", "scripts"]});
    let answer = step(&with_a_new_workflow().await, "check_change", &change, allow).await;
    assert!(answer["reason"].as_str().unwrap().contains(not_its_update), "{answer}");
}

#[tokio::test]
async fn no_edit_adds_a_file_or_brings_one_back() {
    let old = ci("v4", "v4", "22");
    let there: &[_] = &[(NEW, FILE, old.as_str())];
    for (more, why) in [
        ([&[], &[], &[]], "neither it nor the pull request has this one"),
        ([&[], there, &[]], "this one is not there"),
        ([there, &[], there], "the pull request deletes this file"),
        ([there, there, &[]], "this one is not there"),
    ] as [([&[(&str, &str, &str)]; 3], &str); 4]
    {
        // The base branch deleted the last one, the merge does, too.
        let answer = check(&conflict_in_ci(more).await, &both("setup-node@v4", "setup-node@v5")).await;
        let reason = answer["reason"].as_str().unwrap();
        assert!(answer["status"] == "unusable" && reason.contains(why) && reason.contains(NEW), "{why}: {answer}");
    }
}

/// The base branch is at another commit now, with these files.
fn base_moves(hub: &Hub, files: &[(&str, &str, &str)]) {
    hub.files("newer", files);
    hub.compared("newer", "abc123", 1);
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "newer"}}));
}

#[tokio::test]
async fn a_base_branch_that_moved_is_reviewed_again() {
    let (tip, new, other) = (ci("v5", "v4", "22"), ci("v4", "v4", "22"), ci("v4", "v5", "22"));
    let change = both("setup-node@v4", "setup-node@v5");
    for files in [
        // One more workflow, which the guard has not seen; the file is gone; it
        // is up to date by itself.
        vec![(CI, FILE, tip.as_str()), (NEW, FILE, &new), (OTHER, FILE, &new)],
        vec![(CI, FILE, &tip)],
        vec![(CI, FILE, &tip), (NEW, FILE, &other)],
    ] {
        let hub = with_a_new_workflow().await;
        let checked = check(&hub, &change).await;
        assert_eq!(checked["status"], "allowed", "{checked}");
        base_moves(&hub, &files);
        let answer = commit(&hub, &change, &checked).await;
        assert_eq!(answer["status"], "outdated", "{answer}");
        assert!(hub.writes().await.is_empty());
    }

    // As before for files that both have.
    let hub = with_a_new_workflow().await;
    let change = proposed(json!([edit(CI, "setup-node@v4", "setup-node@v5")]));
    let checked = check(&hub, &change).await;
    base_moves(&hub, &[(CI, FILE, &tip), (NEW, FILE, &new), ("a", FILE, "1")]);
    assert_eq!(commit(&hub, &change, &checked).await["status"], "committed");
}
