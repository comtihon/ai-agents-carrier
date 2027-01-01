use super::*;
use crate::github::fixture::{check, pull, running, with, Hub, REPO};
use crate::testing::{build, context, done, fatal, run};

fn payload() -> Value {
    json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42", "issue_title": "T"}})
}

fn step(changes: Value) -> Value {
    with(json!({"id": "step", "type": "github"}), changes)
}

fn node(hub: &Hub, changes: Value) -> Arc<dyn Node> {
    build(
        &GitHubStep::new(hub.github.clone(), hub.effects.clone()),
        step(changes),
        json!([{"id": "t", "type": "github_trigger"}]),
    )
    .unwrap()
}

fn trigger(hub: &Hub, changes: Value) -> Arc<dyn Node> {
    let step = with(json!({"id": "t", "type": "github_trigger"}), changes);
    build(&GitHubTrigger::new(hub.github.clone()), step, json!([])).unwrap()
}

#[tokio::test]
async fn the_trigger_publishes_its_event() {
    let hub = Hub::start().await;
    let update = done(run(&trigger(&hub, json!({})), payload()).await);
    assert_eq!(update["github_event"], payload()["trigger_payload"]);
    let request: Value = serde_json::from_str(update["request"].as_str().unwrap()).unwrap();
    assert_eq!(request["pr_number"], 7);
    let mut state = payload();
    state["request"] = json!("r");
    let update = done(run(&trigger(&hub, json!({"output_key": "gh"})), state).await);
    assert_eq!(update.keys().collect::<Vec<_>>(), ["gh"]);
}

#[tokio::test]
async fn a_closed_pull_request_cancels_the_run_before_any_work() {
    let hub = Hub::start().await;
    for (changes, how) in
        [(json!({"state": "closed"}), "closed"), (json!({"state": "closed", "merged": true}), "merged")]
    {
        hub.pulls(&[with(pull(), changes)]);
        let reason = format!("PR #7 in acme/api is {how} — nothing to do");
        let outcome = run(&trigger(&hub, json!({})), payload()).await;
        assert!(matches!(&outcome, Err(NodeError::CancelRun(r)) if *r == reason), "{outcome:?}");
        // Not even ignore_errors goes on.
        let check = node(&hub, json!({"operation": "check_pr_open", "ignore_errors": true}));
        assert!(matches!(run(&check, payload()).await, Err(NodeError::CancelRun(_))));
    }
    done(run(&trigger(&hub, json!({"skip_if_pr_closed": false})), payload()).await);
    let mut closing = payload();
    closing["trigger_payload"]["action"] = json!("closed");
    done(run(&trigger(&hub, json!({})), closing).await);
    let asked = hub.api.calls("GET").await.len();
    done(run(&trigger(&hub, json!({})), json!({"trigger_payload": {"repo": "acme/api", "branch": "x"}})).await);
    assert_eq!(hub.api.calls("GET").await.len(), asked);
}

#[tokio::test]
async fn a_waiting_run_is_told_when_its_pull_request_is_over() {
    use crate::github::closed_pull_request;
    let hub = Hub::start().await;
    let mut waiting = carrier_core::model::Run::new("r", "wf", "");
    waiting.state = payload().as_object().cloned().unwrap();
    waiting.workflow_definition = Some(json!({"steps": [{"id": "t", "type": "github_trigger"}]}));
    assert_eq!(closed_pull_request(&hub.github, &waiting).await, None);
    hub.pulls(&[with(pull(), json!({"state": "closed"}))]);
    assert!(closed_pull_request(&hub.github, &waiting).await.is_some());
    waiting.workflow_definition =
        Some(json!({"steps": [{"id": "t", "type": "github_trigger", "skip_if_pr_closed": false}]}));
    assert_eq!(closed_pull_request(&hub.github, &waiting).await, None);
}

#[tokio::test]
async fn an_unreachable_github_does_not_stop_a_run() {
    let hub = Hub::start().await;
    hub.api.on(&format!("GET {REPO}/pulls/7"), 403, json!({"message": "forbidden"}));
    done(run(&trigger(&hub, json!({})), payload()).await);
    let update = done(run(&node(&hub, json!({"operation": "check_pr_open"})), payload()).await);
    assert_eq!(update["step"]["result"], json!({"state": "unknown", "merged": false, "checked": false}));
}

#[tokio::test]
async fn comments_and_labels() {
    let hub = Hub::start().await;
    let issue = format!("{REPO}/issues/7");
    hub.api
        .on(&format!("POST {issue}/comments"), 201, json!({"id": 1}))
        .on(&format!("POST {issue}/labels"), 200, json!([]))
        .on(&format!("DELETE {issue}/labels/carrier%2Dfixing"), 200, json!([]))
        .on(&format!("GET {issue}"), 200, json!({"number": 7}));
    let comment = node(&hub, json!({"operation": "comment", "text": "Working on {github_event.issue_title}"}));
    let state = json!({"github_event": payload()["trigger_payload"]});
    let update = done(run(&comment, state).await);
    assert_eq!(
        update["step"],
        json!({"ok": true, "operation": "comment", "repo": "acme/api", "number": 7,
               "result": {"id": 1, "text": "Working on T"}})
    );
    assert_eq!(hub.api.bodies(&format!("POST {issue}/comments")).await, [json!({"body": "Working on T"})]);
    done(run(&node(&hub, json!({"operation": "add_labels", "labels": "triaged, busy"})), payload()).await);
    assert_eq!(hub.api.bodies(&format!("POST {issue}/labels")).await, [json!({"labels": ["triaged", "busy"]})]);
    let remove = json!({"operation": "remove_labels", "labels": ["carrier-fixing", "{extra}"]});
    let mut state = payload();
    state["extra"] = json!("not-there");
    assert_eq!(done(run(&node(&hub, remove), state).await)["step"]["result"], json!({"removed": ["carrier-fixing"]}));
    let get = node(&hub, json!({"repo": "acme/api", "number": 7}));
    assert_eq!(done(run(&get, json!({})).await)["step"]["result"]["number"], 7);
    // The pull request is over: nothing to comment on.
    let mut state = payload();
    state["_pr_closed_cancel"] = json!(true);
    assert!(matches!(run(&comment, state).await, Ok(NodeOutcome::Skipped)));
}

#[tokio::test]
async fn errors_say_what_to_do() {
    let hub = Hub::start().await;
    for (changes, state, message) in [
        (json!({}), json!({}), "not started by a GitHub routing rule"),
        (json!({"number": "x"}), payload(), "not an issue number: 'x'"),
        (json!({"operation": "comment"}), payload(), "comment needs a non-empty text"),
        (json!({"operation": "remove_labels", "labels": []}), payload(), "remove_labels needs at least one label"),
        (json!({"operation": "merge", "merge_method": "octopus"}), payload(), "merge_method must be"),
        (json!({"operation": "merge", "wait_seconds": "soon"}), payload(), "wait_seconds is not a number: 'soon'"),
    ] {
        let error = fatal(run(&node(&hub, changes), state).await);
        assert!(error.contains(message), "{error}");
    }
    let soft = run(&node(&hub, json!({"ignore_errors": true})), json!({})).await;
    assert!(matches!(&soft, Ok(NodeOutcome::SoftFailed { .. })), "{soft:?}");
    let kind = GitHubStep::new(hub.github.clone(), hub.effects.clone());
    assert!(build(&kind, step(json!({"operation": "close"})), json!([])).is_err());
    let blank = Hub::blank(Default::default()).await;
    let error = fatal(run(&node(&blank, json!({"number": 7, "repo": "a/b"})), json!({})).await);
    assert!(error.contains("not configured"), "{error}");
}

fn merge(changes: Value) -> Value {
    with(json!({"operation": "merge", "wait_seconds": 0}), changes)
}

#[tokio::test]
async fn merges_what_is_green_and_allowed() {
    let hub = Hub::start().await;
    let policy = json!({"auto_merge": {"base_branches": ["staging"]}});
    hub.policy(policy).await;
    // A major update: the workflow decided that it is fine.
    hub.pulls(&[with(pull(), json!({"title": "Bump x from 1.0 to 2.0"}))]);
    let update = done(run(&node(&hub, merge(json!({"merge_method": "merge"}))), payload()).await);
    assert_eq!(update["step"]["result"]["merged"], true);
    assert_eq!(hub.merges().await, [json!({"sha": "abc123", "merge_method": "merge"})]);
    hub.pulls(&[with(pull(), json!({"base": {"ref": "main"}}))]);
    let error = fatal(run(&node(&hub, merge(json!({}))), payload()).await);
    assert!(error.contains("not merged: merging into 'main' is never allowed"), "{error}");
    // Repeated after a restart: its own merge is a success.
    hub.pulls(&[with(pull(), json!({"state": "closed", "merged": true}))]);
    let update = done(run(&node(&hub, merge(json!({}))), payload()).await);
    assert_eq!(update["step"]["result"]["already_merged"], true);
    assert_eq!(hub.merges().await.len(), 1);
}

/// The scratch of a merge step that asked to look again after `seconds`.
fn later(outcome: Result<NodeOutcome, NodeError>, seconds: f64) -> Value {
    let Ok(NodeOutcome::Again { after, update, scratch }) = outcome else { panic!("not waiting: {outcome:?}") };
    assert!(update.is_empty());
    assert!((after.as_secs_f64() - seconds).abs() < 1.0, "{after:?}");
    scratch
}

#[tokio::test]
async fn a_merge_looks_again_until_the_checks_are_green() {
    let hub = Hub::start().await;
    hub.policy(json!({"auto_merge": {"base_branches": ["staging"]}})).await;
    hub.checks("abc123", json!([running("t")]));
    let node = node(&hub, merge(json!({"wait_seconds": 1800, "poll_seconds": 45})));
    let first = later(run(&node, payload()).await, 45.0);
    // The pull request stays the one it began with, whatever the state says now.
    let look = |state, scratch: &Value| NodeContext { scratch: Some(scratch.clone()), ..context(state) };
    let second = later(node.run(look(json!({}), &first)).await, 45.0);
    assert_eq!(first, second, "the deadline does not move");
    hub.checks("abc123", json!([check("t", "success")]));
    let update = done(node.run(look(json!({}), &second)).await);
    assert_eq!(
        update["step"],
        json!({"ok": true, "operation": "merge", "repo": "acme/api", "number": 7, "result": {
            "action": "merge", "repo": "acme/api", "pr_number": 7, "merged": true, "sha": "abc123", "reason": null}})
    );
    assert_eq!(hub.merges().await.len(), 1);
}

#[tokio::test]
async fn a_merge_gives_up_at_its_stored_deadline() {
    let hub = Hub::start().await;
    hub.policy(json!({"auto_merge": {"base_branches": ["staging"]}})).await;
    hub.checks("abc123", json!([running("t")]));
    let node = node(&hub, merge(json!({"wait_seconds": 1800})));
    let mut scratch = later(run(&node, payload()).await, 30.0);
    // The last look is at the deadline, not a whole poll later.
    scratch["until"] = json!(Utc::now() + Duration::from_secs(10));
    later(node.run(NodeContext { scratch: Some(scratch.clone()), ..context(payload()) }).await, 10.0);
    scratch["until"] = json!(Utc::now() - Duration::from_secs(1));
    let error = fatal(node.run(NodeContext { scratch: Some(scratch), ..context(payload()) }).await);
    assert!(error.contains("checks not green after 1800 s: check 't' is still in_progress"), "{error}");
}

#[tokio::test]
async fn a_replayed_step_does_not_comment_again() {
    let hub = Hub::start().await;
    let comments = format!("{REPO}/issues/7/comments");
    hub.api.on(&format!("POST {comments}"), 201, json!({"id": 1}));
    let node = node(&hub, json!({"operation": "comment", "text": "hi"}));
    for (recovered, posted) in [(false, 1), (true, 1), (false, 2)] {
        done(node.run(NodeContext { recovered, ..context(payload()) }).await);
        assert_eq!(hub.api.bodies(&format!("POST {comments}")).await.len(), posted, "recovered: {recovered}");
    }
}

#[tokio::test]
async fn only_new_commits_that_do_harm_make_the_work_outdated() {
    let checked = |hub: &Hub, more: Value| {
        let step = json!({"operation": "check_moved", "since": "{sync.result.base_sha}", "max_loops": 3});
        let node = node(hub, with(step, more));
        async move { run(&node, with(payload(), json!({"sync": {"result": {"base_sha": "began"}}}))).await }
    };
    let (green, red) = (json!([check("t", "success")]), json!([check("t", "failure")]));
    for (tip, behind, mergeable, checks, expected) in [
        ("new", 1, json!(false), &green, ("outdated", true)),
        ("new", 1, json!(true), &red, ("outdated", false)),
        ("new", 1, json!(true), &green, ("current", false)),
        // GitHub never got to know it.
        ("new", 1, json!(null), &green, ("current", false)),
        // The coder merged it already.
        ("new", 0, json!(false), &red, ("current", false)),
        ("began", 1, json!(false), &red, ("current", false)),
    ] {
        let hub = Hub::start().await;
        hub.head("abc123", mergeable.clone());
        hub.checks("abc123", checks.clone());
        hub.compared(tip, "abc123", behind);
        hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": tip}}));
        let result = done(checked(&hub, json!({"wait_seconds": 0})).await)["step"]["result"].clone();
        let case = format!("{tip} {behind} {mergeable} {checks}");
        assert_eq!((&result["status"], &result["conflict"]), (&json!(expected.0), &json!(expected.1)), "{case}");
        assert_eq!((&result["base_sha"], &result["rounds_left"]), (&json!(tip), &json!(2)));
        assert_eq!(result["reason"] == "", expected.0 == "current", "{case}");
        assert_eq!(hub.writes().await, [""; 0]);
        // Without the commit it began with nobody can say that it moved.
        let result = done(checked(&hub, json!({"since": "{nothing}"})).await)["step"]["result"].clone();
        assert_eq!(result["status"], "current");
        if mergeable.is_null() {
            assert!(matches!(checked(&hub, json!({})).await, Ok(carrier_graph::NodeOutcome::Again { .. })));
        }
        hub.pulls(&[with(pull(), json!({"state": "closed"}))]);
        assert!(matches!(checked(&hub, json!({})).await, Err(NodeError::CancelRun(_))));
    }
    for wrong in [json!({"operation": "check_moved"}), json!({"operation": "comment", "text": "x", "since": "y"})] {
        let hub = Hub::start().await;
        let step_type = GitHubStep::new(hub.github.clone(), hub.effects.clone());
        let error = build(&step_type, step(wrong), json!([])).err().unwrap().to_string();
        assert!(error.contains("needs since"), "{error}");
    }
}
