use carrier_core::json;

use super::*;
use crate::github::fixture::pull;

fn base() -> Value {
    json!({"installation": {"id": 42}, "repository": {"full_name": "acme/api"}, "sender": {"login": "alice"}})
}

fn with(changes: Value) -> Value {
    crate::github::fixture::with(base(), changes)
}

fn check_run(prs: &[u64]) -> Value {
    let prs: Vec<_> =
        prs.iter().map(|n| json!({"number": n, "base": {"ref": "staging"}, "head": {"ref": "b"}})).collect();
    json!({
        "name": "cloud-build", "head_sha": "abc123", "status": "completed", "conclusion": "failure",
        "check_suite": {"head_branch": "staging"}, "pull_requests": prs,
    })
}

fn issue(author: &str) -> Value {
    json!({
        "number": 12, "title": "Login fails", "body": "It breaks.", "state": "open",
        "html_url": "https://github.com/acme/api/issues/12", "user": {"login": author},
        "labels": [{"name": "carrier"}],
    })
}

fn one(kind: EventKind, payload: &Value) -> GitHubEvent {
    let mut all = events(kind, payload, "d-1");
    assert_eq!(all.len(), 1, "{payload}");
    all.remove(0)
}

#[test]
fn a_check_becomes_one_event_per_pull_request_or_one_for_the_branch() {
    let payload = with(json!({"action": "completed", "check_run": check_run(&[7, 8])}));
    let both = events(EventKind::CheckRun, &payload, "d-1");
    assert_eq!(both.iter().map(|e| e.pr_number).collect::<Vec<_>>(), [Some(7), Some(8)]);
    assert_eq!((both[0].base_branch.as_str(), both[0].conclusion.as_str()), ("staging", "failure"));
    assert_eq!((both[0].installation_id.as_str(), both[0].delivery_id.as_str()), ("42", "d-1"));
    let branch = one(EventKind::CheckRun, &with(json!({"action": "completed", "check_run": check_run(&[])})));
    assert_eq!((branch.pr_number, branch.branch.as_str()), (None, "staging"));
    let created = with(json!({"action": "created", "check_run": check_run(&[7])}));
    assert!(events(EventKind::CheckRun, &created, "").is_empty());
}

#[test]
fn a_failed_update_job_of_dependabot_does_not_say_the_branch_is_broken() {
    let job = |app: &str| {
        let mut check = check_run(&[]);
        check["name"] = json!("Dependabot");
        check["app"] = json!({"slug": app});
        events(EventKind::CheckRun, &with(json!({"action": "completed", "check_run": check})), "")
    };
    assert!(job("github-actions").is_empty());
    assert_eq!(job("google-cloud-build").len(), 1);
}

#[test]
fn pushes_pull_requests_and_alerts() {
    let push = one(EventKind::Push, &with(json!({"ref": "refs/heads/staging", "after": "f00"})));
    assert_eq!((push.branch.as_str(), push.sha.as_str()), ("staging", "f00"));
    assert!(events(EventKind::Push, &with(json!({"ref": "refs/tags/v1"})), "").is_empty());
    let pr = one(EventKind::PullRequest, &with(json!({"action": "opened", "pull_request": pull()})));
    assert_eq!((pr.pr_author.as_str(), pr.base_branch.as_str()), ("dependabot[bot]", "staging"));
    let alert = one(
        EventKind::DependabotAlert,
        &with(json!({"action": "created", "alert": {
        "number": 3, "state": "open", "html_url": "u", "dependency": {"package": {"name": "jinja2"}},
        "security_advisory": {"severity": "high"}}})),
    );
    let facts = (alert.alert_number, alert.alert_package.as_str(), alert.alert_severity.as_str());
    assert_eq!(facts, (Some(3), "jinja2", "high"));
}

#[test]
fn issues_and_comments() {
    let labelled = with(json!({"action": "labeled", "issue": issue("alice"), "label": {"name": "carrier"}}));
    let event = one(EventKind::Issues, &labelled);
    assert_eq!((event.issue_number, event.pr_number, event.issue_is_pr), (Some(12), None, false));
    assert_eq!((event.issue_labels.clone(), event.label.as_str()), (vec!["carrier".to_owned()], "carrier"));
    assert_eq!(event.labels, event.issue_labels);
    assert!(event.request_text().contains("acme/api#12 (Login fails)"), "{}", event.request_text());

    let comment = json!({"id": 501, "body": "y".repeat(20_000), "user": {"login": "bob"}});
    let mut payload = with(json!({"action": "created", "issue": issue("alice"), "comment": comment}));
    let event = one(EventKind::IssueComment, &payload);
    assert_eq!((event.comment_id, event.comment_author.as_str()), (Some(501), "bob"));
    assert!(event.comment_body.chars().count() < MAX_TEXT + 40);
    assert!(event.comment_body.ends_with("[... cut by carrier]"));
    payload["issue"]["pull_request"] = json!({"url": "u"});
    let event = one(EventKind::IssueComment, &payload);
    assert_eq!((event.issue_is_pr, event.pr_number, event.pr_author.as_str()), (true, Some(12), "alice"));
    for action in ["edited", "deleted"] {
        payload["action"] = json!(action);
        assert!(events(EventKind::IssueComment, &payload, "").is_empty());
    }
}

#[test]
fn recognises_what_carriers_app_wrote() {
    let bot = "carrier-test[bot]";
    let via = json!({"id": 1234, "slug": "carrier-test"});
    let comment = |author: &str, via: Value| {
        let comment = json!({"id": 1, "body": "x", "user": {"login": author}, "performed_via_github_app": via});
        let sender = json!({"login": author});
        one(
            EventKind::IssueComment,
            &with(json!({"action": "created", "sender": sender, "issue": issue("alice"), "comment": comment})),
        )
    };
    assert!(comment(bot, Value::Null).is_own("1234", "carrier-test"));
    assert!(comment("x", via.clone()).is_own("1234", "") && comment("x", via.clone()).is_own("", "carrier-test"));
    assert!(!comment("bob", Value::Null).is_own("1234", "carrier-test"));
    assert!(!comment("other[bot]", json!({"id": 9, "slug": "other"})).is_own("1234", "carrier-test"));
    // Somebody labelling an issue the App opened is that person's action.
    let mut opened = issue(bot);
    opened["performed_via_github_app"] = via;
    let labelled = with(json!({"action": "labeled", "issue": opened}));
    assert!(!one(EventKind::Issues, &labelled).is_own("1234", "carrier-test"));
    let by_app = with(json!({"action": "opened", "issue": opened, "sender": {"login": bot}}));
    assert!(one(EventKind::Issues, &by_app).is_own("1234", "carrier-test"));
}
