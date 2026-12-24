use std::sync::Arc;

use carrier_core::{json, Object, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};

use super::uv_lock::tests::lock;
use crate::github::fixture::{blob_id, pull, with, Files, Hub, BRANCH_PATH, REPO};
use crate::github::{AgentAccess, GitHubStep, ResolveTool};
use crate::testing::{build, context, done, fatal, object};

const FILE: &str = "100644";
const LINK: &str = "120000";
const MODULE: &str = "160000";

fn node(hub: &Hub, changes: Value) -> Arc<dyn Node> {
    let step = with(json!({"id": "sync", "type": "github", "operation": "sync_branch"}), changes);
    build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), step, json!([])).unwrap()
}

/// One look; `scratch` is what the last one left.
async fn look(node: &Arc<dyn Node>, scratch: Option<Value>) -> Result<NodeOutcome, NodeError> {
    let state = json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}});
    node.run(NodeContext { scratch, ..context(state) }).await
}

fn waiting(outcome: Result<NodeOutcome, NodeError>) -> Value {
    let Ok(NodeOutcome::Again { scratch, .. }) = outcome else { panic!("not waiting: {outcome:?}") };
    scratch
}

fn result(outcome: Result<NodeOutcome, NodeError>) -> Value {
    done(outcome)["sync"]["result"].clone()
}

async fn sync(hub: &Hub) -> Value {
    result(look(&node(hub, json!({})), None).await)
}

fn moves() -> String {
    format!("PATCH {REPO}/git/refs/heads/{BRANCH_PATH}")
}

/// Both sides updated another package.
fn locked() -> [[(&'static str, &'static str, String); 2]; 3] {
    let files = |httpx: &'static str, uvicorn: &'static str| {
        let asked = format!(
            "[project]\nname = \"app\"\ndependencies = [\n    \"httpx=={httpx}\",\n    \"uvicorn=={uvicorn}\",\n]\n"
        );
        let (a, b) = (format!("=={httpx}"), format!("=={uvicorn}"));
        let locked = lock(&[("httpx", &a, httpx, &[]), ("uvicorn", &b, uvicorn, &[])]);
        [("pyproject.toml", FILE, asked), ("uv.lock", FILE, locked)]
    };
    [files("0.28.0", "0.30.0"), files("0.28.1", "0.30.0"), files("0.28.0", "0.31.0")]
}

fn borrowed<'a>(files: &'a [(&'a str, &'a str, String)]) -> Vec<(&'a str, &'a str, &'a str)> {
    files.iter().map(|(path, mode, content)| (*path, *mode, content.as_str())).collect()
}

fn lock_conflict(hub: &Hub) {
    let sides = locked();
    let [last, head, tip] = sides.each_ref().map(|files| borrowed(files));
    hub.diverged(&last, &head, &tip);
}

#[tokio::test]
async fn a_lock_file_conflict_ends_with_a_commit_with_two_parents() {
    let hub = Hub::start().await;
    lock_conflict(&hub);
    let node = node(&hub, json!({}));
    let scratch = waiting(look(&node, None).await);

    let trees = hub.api.bodies(&format!("POST {REPO}/git/trees")).await;
    let locks = lock(&[("httpx", "==0.28.1", "0.28.1", &[]), ("uvicorn", "==0.31.0", "0.31.0", &[])]);
    let asked = "[project]\nname = \"app\"\ndependencies = [\n    \"httpx==0.28.1\",\n    \"uvicorn==0.31.0\",\n]\n";
    let file = |path: &str, content: &str| json!({"path": path, "mode": FILE, "type": "blob", "content": content});
    assert_eq!(
        trees,
        [json!({"base_tree": "tiptree", "tree": [file("pyproject.toml", asked), file("uv.lock", &locks)]})]
    );
    let commits = hub.api.bodies(&format!("POST {REPO}/git/commits")).await;
    assert_eq!(commits[0]["parents"], json!(["abc123", "tip"]));
    assert_eq!(commits[0]["tree"], "merged-tree");
    assert_eq!(hub.api.bodies(&moves()).await, [json!({"sha": "merged", "force": false})]);

    // GitHub shows the old head for a moment, and a restart does not repeat it.
    let scratch = waiting(look(&node, Some(scratch)).await);
    hub.head("merged", json!(null));
    hub.compared("tip", "merged", 0);
    let report = result(look(&node, Some(scratch)).await);
    assert_eq!(report, json!({"status": "merged", "head_sha": "merged", "conflicts": [], "reason": null}));
    assert_eq!(hub.writes().await.len(), 3);
}

#[tokio::test]
async fn nothing_happens_when_the_branch_is_up_to_date() {
    let hub = Hub::start().await;
    hub.diverged(&[], &[], &[]);
    hub.compared("tip", "abc123", 0);
    assert_eq!(sync(&hub).await["status"], "up_to_date");
    assert!(hub.writes().await.is_empty());
}

#[tokio::test]
async fn github_merges_what_does_not_conflict() {
    let hub = Hub::start().await;
    hub.diverged(&[], &[], &[]);
    hub.head("abc123", json!(null));
    let node = node(&hub, json!({}));
    let scratch = waiting(look(&node, None).await);
    assert!(hub.writes().await.is_empty(), "GitHub is still looking");
    hub.head("abc123", json!(true));
    let scratch = waiting(look(&node, Some(scratch)).await);
    let update = format!("PUT {REPO}/pulls/7/update-branch");
    assert_eq!(hub.api.bodies(&update).await, [json!({"expected_head_sha": "abc123"})]);
    let scratch = waiting(look(&node, Some(scratch)).await);
    // A failed look is not the end.
    hub.api.on(&format!("GET {REPO}/pulls/7"), 502, json!({}));
    let scratch = waiting(look(&node, Some(scratch)).await);
    hub.head("new", json!(null));
    hub.compared("tip", "new", 0);
    let report = result(look(&node, Some(scratch)).await);
    assert_eq!((&report["status"], &report["head_sha"]), (&json!("updated"), &json!("new")));
    assert_eq!(hub.writes().await.len(), 1);
}

#[tokio::test]
async fn a_head_that_moved_meanwhile_starts_it_again() {
    let hub = Hub::start().await;
    lock_conflict(&hub);
    hub.api.on(&moves(), 422, json!({"message": "Update is not a fast forward"}));
    let node = node(&hub, json!({}));
    let mut scratch = waiting(look(&node, None).await);
    // Somebody pushed something that is up to date.
    hub.head("pushed", json!(true));
    hub.compared("tip", "pushed", 0);
    let report = result(look(&node, Some(scratch.clone())).await);
    assert_eq!((&report["status"], &report["head_sha"]), (&json!("up_to_date"), &json!("pushed")));
    // Refused for another reason, it is not tried for ever.
    hub.head("abc123", json!(false));
    for _ in 0..3 {
        scratch = waiting(look(&node, Some(scratch)).await);
    }
    let report = result(look(&node, Some(scratch)).await);
    assert_eq!(report["status"], "conflict");
    assert!(report["reason"].as_str().unwrap().contains("not a fast forward"), "{report}");
}

#[tokio::test]
async fn other_conflicts_are_reported_and_nothing_is_changed() {
    let cases: [(&str, [Files<'_>; 3]); 6] = [
        ("same lines", [&[("a.py", FILE, "1\n")], &[("a.py", FILE, "2\n")], &[("a.py", FILE, "3\n")]]),
        ("binary", [&[("a.py", FILE, "\u{ff}1")], &[("a.py", FILE, "\u{ff}2")], &[("a.py", FILE, "\u{ff}3")]]),
        ("symlink", [&[("a.py", LINK, "x")], &[("a.py", LINK, "y")], &[("a.py", LINK, "z")]]),
        ("submodule", [&[("a.py", MODULE, "x")], &[("a.py", MODULE, "y")], &[("a.py", MODULE, "z")]]),
        ("deleted", [&[("a.py", FILE, "1\n")], &[], &[("a.py", FILE, "3\n")]]),
        ("directory", [&[], &[("a.py", FILE, "1\n")], &[("a.py/b", FILE, "3\n")]]),
    ];
    for (why, [last, head, tip]) in cases {
        let hub = Hub::start().await;
        hub.diverged(last, head, tip);
        let report = sync(&hub).await;
        assert_eq!((&report["status"], &report["conflicts"]), (&json!("conflict"), &json!(["a.py"])), "{why}");
        assert_eq!(report["head_sha"], "abc123");
        assert!(report["reason"].as_str().unwrap().contains(why), "{why}: {report}");
        assert!(hub.writes().await.is_empty(), "{why}");
    }
}

#[tokio::test]
async fn changes_of_one_side_are_taken_as_they_are() {
    let hub = Hub::start().await;
    hub.diverged(
        &[("a", FILE, "1"), ("b", FILE, "1"), ("gone", FILE, "1"), ("link", LINK, "x"), ("mode", FILE, "1")],
        &[("a", FILE, "2"), ("b", FILE, "1"), ("link", LINK, "y"), ("mode", "100755", "1")],
        &[("a", FILE, "1"), ("b", FILE, "2"), ("gone", FILE, "1"), ("link", LINK, "x"), ("mode", FILE, "2")],
    );
    waiting(look(&node(&hub, json!({})), None).await);
    let trees = hub.api.bodies(&format!("POST {REPO}/git/trees")).await;
    let blob = |path: &str, mode: &str, content: &str| json!({"path": path, "mode": mode, "type": "blob", "sha": blob_id(content)});
    let gone = json!({"path": "gone", "mode": FILE, "type": "blob", "sha": null});
    let expected = json!([blob("a", FILE, "2"), gone, blob("link", LINK, "y"), blob("mode", "100755", "2")]);
    assert_eq!(trees[0]["tree"], expected);
}

#[tokio::test]
async fn branches_carrier_must_not_write_to() {
    let head = |changes: Value| {
        let mut pr = with(pull(), json!({"mergeable": true}));
        pr["head"] = with(pr["head"].clone(), changes);
        pr
    };
    let cases = [
        (head(json!({"repo": {"full_name": "mallory/api"}})), "another repository"),
        (head(json!({"repo": null})), "another repository"),
        (head(json!({"ref": "main"})), "protected"),
        (head(json!({"ref": "release"})), "protected"),
    ];
    for (pr, why) in cases {
        let hub = Hub::start().await;
        lock_conflict(&hub);
        hub.api.on(&format!("GET {REPO}/branches/release"), 200, json!({"protected": true}));
        hub.pulls(&[pr]);
        let report = sync(&hub).await;
        assert_eq!((&report["status"], &report["conflicts"]), (&json!("conflict"), &json!([])));
        assert!(report["reason"].as_str().unwrap().contains(why), "{report}");
        assert!(hub.writes().await.is_empty());
    }
}

#[tokio::test]
async fn a_missing_permission_is_named() {
    for mergeable in [true, false] {
        let hub = Hub::start().await;
        lock_conflict(&hub);
        hub.head("abc123", json!(mergeable));
        let refusal = json!({"message": "Resource not accessible by integration"});
        hub.api.on(&moves(), 403, refusal.clone()).on(&format!("PUT {REPO}/pulls/7/update-branch"), 403, refusal);
        let report = sync(&hub).await;
        assert_eq!(report["status"], "conflict");
        let reason = report["reason"].as_str().unwrap();
        assert!(reason.contains("Workflows: write") && reason.contains("Contents: write"), "{reason}");
    }
}

#[tokio::test]
async fn closed_pull_requests_and_late_answers() {
    let hub = Hub::start().await;
    lock_conflict(&hub);
    hub.head("abc123", json!(null));
    let node = node(&hub, json!({"wait_seconds": 0}));
    assert!(fatal(look(&node, None).await).contains("within 0 s"));
    hub.pulls(&[with(pull(), json!({"state": "closed"}))]);
    assert!(matches!(look(&node, None).await, Err(NodeError::CancelRun(_))));
}

/// A conflict in `a.py`, next to one that carrier settles.
fn conflict(hub: &Hub) {
    let [mut last, mut head, mut tip] = locked().map(Vec::from);
    last.push(("a.py", FILE, "1\n".into()));
    head.push(("a.py", FILE, "2\n".into()));
    tip.push(("a.py", FILE, "3\n".into()));
    hub.diverged(&borrowed(&last), &borrowed(&head), &borrowed(&tip));
}

async fn resolve(hub: &Hub, permissions: Value, more: Value) -> carrier_core::Result<Value> {
    let repositories = ["acme/api".to_owned()];
    let permissions = serde_json::from_value(permissions).unwrap();
    let access = AgentAccess { github: &hub.github, repositories: &repositories, permissions: &permissions };
    let arguments: Object = object(with(json!({"owner": "acme", "repo": "api", "pullNumber": 7}), more));
    ResolveTool(access).call(arguments).await
}

#[tokio::test]
async fn an_agent_finishes_the_merge_with_the_files_it_resolved() {
    let hub = Hub::start().await;
    conflict(&hub);
    let write = json!({"contents": "write"});
    let first = resolve(&hub, write.clone(), json!({})).await.unwrap();
    assert_eq!(
        (&first["status"], &first["head_sha"], &first["base_sha"], &first["merge_base_sha"]),
        (&json!("conflict"), &json!("abc123"), &json!("tip"), &json!("last"))
    );
    assert_eq!(first["conflicts"], json!([{"path": "a.py", "reason": "both sides changed the same lines"}]));
    assert!(hub.writes().await.is_empty());

    let at = json!({"head_sha": "abc123", "base_sha": "tip"});
    let files = |files: Value| with(at.clone(), json!({"files": files}));
    let other = resolve(&hub, write.clone(), files(json!([{"path": "b.py", "content": "x"}]))).await.unwrap();
    assert_eq!(other["conflicts"].as_array().unwrap().len(), 2, "one is open, one was never in conflict: {other}");
    assert!(hub.writes().await.is_empty());

    let merged = resolve(&hub, write, files(json!([{"path": "a.py", "content": "23\n"}]))).await.unwrap();
    assert_eq!(merged, json!({"status": "merged", "head_sha": "merged"}));
    let trees = hub.api.bodies(&format!("POST {REPO}/git/trees")).await;
    assert_eq!(trees[0]["tree"][0], json!({"path": "a.py", "mode": FILE, "type": "blob", "content": "23\n"}));
    assert_eq!(trees[0]["tree"].as_array().unwrap().len(), 3);
    let commits = hub.api.bodies(&format!("POST {REPO}/git/commits")).await;
    assert_eq!(commits[0]["parents"], json!(["abc123", "tip"]));
    // The token is as narrow as the agent's.
    let minted = hub.api.bodies("POST /app/installations/42/access_tokens").await;
    assert_eq!(minted.last().unwrap(), &json!({"repositories": ["api"], "permissions": {"contents": "write"}}));
}

#[tokio::test]
async fn what_an_agent_may_not_resolve() {
    let write = || json!({"contents": "write"});
    let file = || json!([{"path": "a.py", "content": "x"}]);
    let at = |head: &str, files: Value| json!({"head_sha": head, "base_sha": "tip", "files": files});
    let marked = json!([{"path": "a.py", "content": "<<<<<<< a\n1\n=======\n2\n>>>>>>> b\n"}]);
    let cases = [
        (json!({"contents": "read"}), at("abc123", file()), "contents: write"),
        (json!({"issues": "write"}), at("abc123", file()), "contents: write"),
        (write(), json!({"repo": "other"}), "github_repositories"),
        (write(), at("old", file()), "the branch is at abc123 now"),
        (write(), json!({"files": file()}), "the branch is at abc123 now"),
        (write(), at("abc123", marked), "conflict markers"),
        (write(), at("abc123", json!([{"path": "a.py"}])), "either content or delete"),
        (write(), json!({"head_sha": "abc123", "base_sha": "elsewhere", "files": file()}), "not a commit of 'staging'"),
        (write(), json!({"branch": "main"}), "unknown field"),
    ];
    for (permissions, arguments, why) in cases {
        let hub = Hub::start().await;
        conflict(&hub);
        hub.compared("elsewhere", "tip", 1);
        let error = resolve(&hub, permissions, arguments).await.unwrap_err().to_string();
        assert!(error.contains(why), "{why}: {error}");
        assert!(hub.writes().await.is_empty(), "{why}");
    }
    let hub = Hub::start().await;
    conflict(&hub);
    let mut fork = pull();
    fork["head"]["repo"]["full_name"] = json!("mallory/api");
    hub.pulls(&[fork]);
    let error = resolve(&hub, write(), at("abc123", file())).await.unwrap_err();
    assert!(error.to_string().contains("another repository"), "{error}");
}
