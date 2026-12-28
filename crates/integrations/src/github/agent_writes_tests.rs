use carrier_core::json;

use super::*;
use crate::github::fixture::{pull, with, Hub, REPO};
use crate::testing::object;

async fn hub() -> Hub {
    let hub = Hub::start().await;
    for (branch, protected) in [("release", true), ("ada/feature", false), ("carrier/fix%2Dbase%2D1", false)] {
        let path = format!("GET {REPO}/branches/{branch}");
        hub.api.on(&path, 200, json!({"protected": protected}));
    }
    hub.api.on(&format!("GET {REPO}/branches/carrier/setup%2Dgithub%2D1"), 200, json!({"protected": false}));
    hub
}

async fn ask(hub: &Hub, tool: &str, arguments: Value) -> Option<String> {
    let arguments = with(json!({"owner": "acme", "repo": "api"}), arguments);
    refusal(&hub.github, tool, &object(arguments), false).await.unwrap()
}

#[tokio::test]
async fn agents_write_to_no_branch_that_people_release_from() {
    let hub = hub().await;
    hub.api.on(&format!("GET {REPO}"), 200, json!({"default_branch": "trunk"}));
    for tool in ["push_files", "create_or_update_file", "delete_file"] {
        for branch in
            ["trunk", "main", "Master", "release", "refs/heads/trunk", " trunk ", "", "carrier/setup-github-1"]
        {
            assert!(ask(&hub, tool, json!({"branch": branch})).await.is_some(), "{tool} {branch}");
        }
        assert!(ask(&hub, tool, json!({})).await.unwrap().contains("default branch"));
        for branch in ["ada/feature", "carrier/fix-base-1", "new"] {
            assert_eq!(ask(&hub, tool, json!({"branch": branch})).await, None, "{tool} {branch}");
        }
        // One of carrier's that is not there would be a new one.
        assert!(ask(&hub, tool, json!({"branch": "carrier/upstream-sync-x"})).await.is_some());
    }
    assert!(ask(&hub, "create_branch", json!({"branch": "carrier/fix-base-2"})).await.is_some());
    assert_eq!(ask(&hub, "create_branch", json!({"branch": "carrier/sentry-1"})).await, None);
}

#[tokio::test]
async fn agents_open_pull_requests_but_neither_merge_nor_pose_as_carrier() {
    let hub = hub().await;
    assert_eq!(ask(&hub, "create_pull_request", json!({"head": "ada/feature", "base": "main"})).await, None);
    for head in ["carrier/fix-base-1", "acme:carrier/upstream-sync-1"] {
        assert!(ask(&hub, "create_pull_request", json!({"head": head, "base": "main"})).await.is_some(), "{head}");
    }
    assert!(ask(&hub, "merge_pull_request", json!({"pullNumber": 7})).await.unwrap().contains("never merge"));
    // The base branch goes into the head, which may be a release branch.
    assert!(ask(&hub, "update_pull_request_branch", json!({})).await.is_some());
    for (branch, refused) in [("release", true), ("ada/feature", false)] {
        let head = json!({"ref": branch, "sha": "abc123", "repo": {"full_name": "acme/api"}});
        hub.pulls(&[with(pull(), json!({"head": head}))]);
        let answer = ask(&hub, "update_pull_request_branch", json!({"pullNumber": 7})).await;
        assert_eq!(answer.is_some(), refused, "{branch}");
    }
}

#[tokio::test]
async fn agents_label_with_everything_but_carriers_labels() {
    let hub = hub().await;
    let now = |labels: Value| {
        let named: Vec<Value> = labels.as_array().unwrap().iter().map(|name| json!({"name": name})).collect();
        hub.api.on(&format!("GET {REPO}/issues/7"), 200, json!({"number": 7, "labels": named}));
    };
    for tool in ["issue_write", "update_issue", "update_issue_labels"] {
        now(json!(["bug", "carrier-needs-human"]));
        for (labels, refused) in [
            (json!(["bug", "carrier-needs-human", "ui"]), false),
            (json!(["bug"]), true),
            (json!([]), true),
            (json!(["bug", "carrier-needs-human", "Carrier-Approved"]), true),
            (json!([{"name": "carrier-approved"}, {"name": "carrier-needs-human"}]), true),
            (json!("carrier-needs-human, ui"), false),
            (Value::Null, false),
        ] {
            let answer = ask(&hub, tool, json!({"method": "update", "issue_number": 7, "labels": labels})).await;
            assert_eq!(answer.is_some(), refused, "{tool} {labels}: {answer:?}");
        }
    }
    assert_eq!(ask(&hub, "issue_write", json!({"method": "create", "labels": ["bug"]})).await, None);
    assert!(ask(&hub, "issue_write", json!({"method": "create", "labels": ["carrier-fixing"]})).await.is_some());
    // Renaming one gives it to everything that has the other.
    for names in [json!({"name": "carrier-approved"}), json!({"name": "bug", "new_name": "carrier-approved"})] {
        assert!(ask(&hub, "label_write", names).await.is_some());
    }
    assert_eq!(ask(&hub, "label_write", json!({"name": "bug"})).await, None);
}

#[tokio::test]
async fn agents_comment_but_not_with_an_approval() {
    let hub = hub().await;
    let record = "<!-- carrier:approved head=abc123 base=main -->";
    for tool in ["add_issue_comment", "pull_request_review_write"] {
        assert_eq!(ask(&hub, tool, json!({"issue_number": 7, "body": "I approve"})).await, None);
        assert!(ask(&hub, tool, json!({"issue_number": 7, "body": record})).await.is_some());
    }
    // A file may say whatever it wants.
    let files = json!({"branch": "ada/feature", "files": [{"path": "a", "content": record}]});
    assert_eq!(ask(&hub, "push_files", files).await, None);
}

#[tokio::test]
async fn what_nobody_knows_is_refused_unless_it_only_reads() {
    let hub = hub().await;
    for tool in ["get_file_contents", "list_commits", "search_code", "pull_request_read", "actions_get", "actions_list"]
    {
        assert_eq!(ask(&hub, tool, json!({})).await, None, "{tool}");
    }
    assert!(ask(&hub, "force_push", json!({})).await.unwrap().contains("does not know"));
    assert_eq!(refusal(&hub.github, "force_push", &object(json!({})), true).await, Ok(None));
    assert!(refusal(&hub.github, "merge_pull_request", &object(json!({})), true).await.unwrap().is_some());
    // A repository that cannot be named is no way around.
    assert!(refusal(&hub.github, "push_files", &object(json!({"branch": "x"})), false).await.is_err());
}
