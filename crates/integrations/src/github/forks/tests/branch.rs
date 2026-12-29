//! `sync_branch` and `merge_base_branch` on the pull request: the fork's branch
//! goes into upstream's.

use super::*;
use crate::github::fixture::{blob_id, resolve_as, Files, SYNC_PATH};

const CI: &str = ".github/workflows/ci.yml";
const TREES: &str = "POST /repos/acme/api/git/trees";

async fn synced(hub: &Hub) -> Outcome {
    let step = json!({"id": "sync", "type": "github", "operation": "sync_branch"});
    let kind = GitHubStep::new(hub.github.clone(), hub.effects.clone());
    let state = json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}});
    build(&kind, step, json!([])).unwrap().run(context(state)).await
}

/// The branch and the fork both changed the workflow since `last`.
async fn conflicting(code: [&'static str; 3], fork: Option<&'static str>) -> Hub {
    let hub = Hub::with_second_app().await;
    hub.fork();
    let ci = |content: Option<&'static str>| content.map(|content| (CI, "100644", content));
    let sides = [Some("1"), Some("2"), fork];
    let files: Vec<Vec<_>> =
        (0..3).map(|i| [("a", "100644", code[i])].into_iter().chain(ci(sides[i])).collect()).collect();
    let [last, head, tip]: [Files<'_>; 3] = [&files[0], &files[1], &files[2]];
    hub.diverged(last, head, tip);
    hub.compared("tip", "abc123", 1);
    hub.update(with(fork_update(), json!({"mergeable": false})));
    hub.api.on(&format!("PATCH {REPO}/git/refs/heads/{SYNC_PATH}"), 200, json!({}));
    hub.merged_files(&[("a", "100644", "2")].into_iter().chain(ci(fork)).collect::<Vec<_>>());
    hub
}

#[tokio::test]
async fn the_forks_side_of_a_workflow_counts() {
    // Nobody is asked, and no coder is paid, whatever else changed.
    let hub = conflicting(["1", "2", "1"], Some("3")).await;
    waiting(synced(&hub).await);
    // The tree is relative to the fork's, which has its version.
    assert_eq!(hub.api.bodies(TREES).await[0]["tree"][0]["path"], "a");

    let hub = conflicting(["1", "2", "1"], None).await;
    waiting(synced(&hub).await);
    let tree = hub.api.bodies(TREES).await[0]["tree"].clone();
    assert_eq!(tree, json!([{"path": "a", "mode": "100644", "type": "blob", "sha": blob_id("2")}]));

    // Only the code is left to decide.
    let hub = conflicting(["1", "2", "3"], Some("3")).await;
    let report = done(synced(&hub).await)["sync"]["result"].clone();
    assert_eq!((&report["status"], &report["conflicts"]), (&json!("conflict"), &json!(["a"])));
}

/// An agent decides about the code only: the workflow both sides changed is
/// settled for the fork, and nothing it sends or GitHub mixes changes that.
#[tokio::test]
async fn an_agent_finishes_the_merge_with_the_forks_workflow() {
    let write = || json!({"contents": "write"});
    let finish = |files: Value| json!({"head_sha": "abc123", "base_sha": "tip", "files": files});
    let a = json!({"path": "a", "content": "23"});
    let ready = || async {
        let hub = conflicting(["1", "2", "3"], Some("3")).await;
        hub.merged_files(&[("a", "100644", "23"), (CI, "100644", "3")]);
        hub
    };

    let hub = ready().await;
    let first = resolve_as(&hub, Some(SECOND), write(), json!({})).await.unwrap();
    assert_eq!((&first["status"], first["conflicts"].as_array().unwrap().len()), (&json!("conflict"), 1), "{first}");
    assert_eq!(first["conflicts"][0]["path"], "a");
    let merged = resolve_as(&hub, Some(SECOND), write(), finish(json!([a]))).await.unwrap();
    assert_eq!(merged, json!({"status": "merged", "head_sha": "merged", "app": SECOND}));
    assert_eq!(hub.api.bodies(COMMITS).await[0]["parents"], json!(["abc123", "tip"]));
    assert_eq!(hub.api.bodies(SYNCED).await, [json!({"sha": "merged", "force": false})]);

    // Upstream's version, from the agent or in the tree of GitHub.
    let hub = ready().await;
    let upstreams = json!({"path": CI, "content": "2"});
    let error = resolve_as(&hub, Some(SECOND), write(), finish(json!([a, upstreams]))).await.unwrap_err();
    assert!(error.to_string().contains("agents may not change workflow files"), "{error}");
    assert!(hub.writes().await.is_empty());
    hub.merged_files(&[("a", "100644", "23"), (CI, "100644", "2")]);
    let error = resolve_as(&hub, Some(SECOND), write(), finish(json!([a]))).await.unwrap_err();
    assert!(error.to_string().contains("nothing was committed"), "{error}");
    assert!(hub.api.bodies(COMMITS).await.is_empty() && hub.api.bodies(SYNCED).await.is_empty());
}
