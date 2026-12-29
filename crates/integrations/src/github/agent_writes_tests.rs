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
async fn a_rule_against_force_pushes_alone_does_not_stop_agents() {
    let force = json!({"type": "non_fast_forward"});
    let cases = [
        (false, 200, json!([force]), true),
        (false, 200, json!([force, force]), true),
        (false, 200, json!([force, {"type": "pull_request"}]), false),
        (false, 200, json!([{"type": "deletion"}]), false),
        (false, 200, json!([{"type": "update"}]), false),
        (false, 200, json!([]), false),
        (false, 200, json!(vec![force.clone(); 100]), false),
        (false, 404, json!({"message": "Not Found"}), false),
        // Classic protection counts whatever the rulesets say.
        (true, 200, json!([force]), false),
    ];
    for (classic, status, rules, allowed) in cases {
        let hub = hub().await;
        let view = json!({"protected": true, "protection": {"enabled": classic}});
        hub.api.on(&format!("GET {REPO}/branches/updates/1"), 200, view).on(
            &format!("GET {REPO}/rules/branches/updates/1"),
            status,
            rules.clone(),
        );
        let answer = ask(&hub, "push_files", json!({"branch": "updates/1"})).await;
        assert_eq!(answer.is_none(), allowed, "classic {classic}: {status} {rules}");
        // The names stay out of reach, whatever their rules.
        assert!(ask(&hub, "push_files", json!({"branch": "main"})).await.is_some());
    }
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

/// The server must not change another one than the one that was looked at.
#[tokio::test]
async fn a_call_names_one_issue_or_pull_request_and_clearly() {
    let hub = hub().await;
    let labels = json!([{"name": "carrier-needs-human"}]);
    hub.api.on(&format!("GET {REPO}/issues/7"), 200, json!({"number": 7, "labels": labels}));
    hub.api.on(&format!("GET {REPO}/issues/8"), 200, json!({"number": 8, "labels": []}));
    for number in [json!(7.0), json!("7.0"), json!(-7), json!("seven"), json!(""), json!([7])] {
        let answer = ask(&hub, "issue_write", json!({"method": "update", "issue_number": number, "labels": []})).await;
        assert!(answer.unwrap().contains("whole number"), "{number}");
    }
    let update = |numbers: Value| with(json!({"method": "update", "labels": []}), numbers);
    let two = ask(&hub, "issue_write", update(json!({"issue_number": 7, "number": 8}))).await;
    assert!(two.unwrap().contains("not several"));
    assert_eq!(ask(&hub, "issue_write", update(json!({}))).await.unwrap(), "name the issue");
    assert_eq!(ask(&hub, "issue_write", update(json!({"issue_number": "8", "number": 8}))).await, None);

    let head = json!({"ref": "ada/feature", "sha": "abc123", "repo": {"full_name": "acme/api"}});
    hub.pulls(&[with(pull(), json!({"head": head}))]);
    let both = ask(&hub, "update_pull_request_branch", json!({"pullNumber": 8, "issue_number": 7})).await;
    assert!(both.unwrap().contains("not several"));
    let unclear = ask(&hub, "update_pull_request_branch", json!({"pullNumber": 7.0})).await;
    assert!(unclear.unwrap().contains("whole number"));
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
