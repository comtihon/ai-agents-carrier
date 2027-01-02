use super::*;
use carrier_core::ports::MaintenanceJob as _;

use crate::github::fixture::{pull, with, Hub, REPO};
use crate::github::GitHubStep;
use crate::testing::{build, context, done, fatal, run};

async fn hub() -> Hub {
    let hub = Hub::start().await;
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([]));
    hub.api.on(&format!("POST {REPO}/pulls/7/reviews"), 200, json!({"id": 5})).on(
        &format!("PUT {REPO}/pulls/7/reviews/5/dismissals"),
        200,
        json!({}),
    );
    hub
}

fn node(hub: &Hub, step: Value) -> Result<std::sync::Arc<dyn carrier_graph::Node>> {
    let step = with(json!({"id": "step", "type": "github"}), step);
    build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), step, json!([]))
}

fn state() -> Value {
    json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}, "seen": "abc123",
           "onto": "staging"})
}

fn approval() -> Value {
    json!({"operation": "submit_review", "verdict": "approve", "expected_head_sha": "{seen}",
           "expected_base_branch": "{onto}", "text": "Fine."})
}

/// Pull request 7 with another head.
fn moved() -> Value {
    let mut pr = pull();
    pr["head"]["sha"] = json!("newer");
    pr
}

/// Pull request 7 into another branch.
fn retargeted() -> Value {
    with(pull(), json!({"base": {"ref": "main", "repo": {"full_name": "acme/api"}}}))
}

async fn result(hub: &Hub, step: Value) -> Value {
    done(run(&node(hub, step).unwrap(), state()).await)["step"]["result"].clone()
}

#[tokio::test]
async fn a_review_names_the_commit_it_is_about() {
    let hub = hub().await;
    let approved = result(&hub, approval()).await;
    assert_eq!((&approved["status"], &approved["approved"]), (&json!("posted"), &json!(true)), "{approved}");
    let commented =
        result(&hub, with(approval(), json!({"id": "other", "output_key": "step", "verdict": "comment"}))).await;
    assert_eq!(commented["approved"], false);
    let refused =
        result(&hub, with(approval(), json!({"id": "third", "output_key": "step", "verdict": "request_changes"})))
            .await;
    assert_eq!((&refused["status"], &refused["approved"]), (&json!("posted"), &json!(false)));
    let posted = hub.api.bodies(&format!("POST {REPO}/pulls/7/reviews")).await;
    assert_eq!(posted[2]["event"], "REQUEST_CHANGES");
    assert_eq!(posted[0], json!({"commit_id": "abc123", "event": "APPROVE", "body": "Fine."}));
    assert_eq!(posted[1]["event"], "COMMENT");
}

#[tokio::test]
async fn a_commit_nobody_reviewed_is_not_approved() {
    let hub = hub().await;
    hub.pulls(&[moved()]);
    let refused = result(&hub, approval()).await;
    assert_eq!((&refused["status"], &refused["approved"]), (&json!("outdated"), &json!(false)), "{refused}");
    // Nor when the workflow does not know what was reviewed.
    for field in ["expected_head_sha", "expected_base_branch"] {
        hub.pulls(&[pull()]);
        let unknown = result(&hub, with(approval(), json!({field: "{nothing.here}"}))).await;
        assert!(unknown["reason"].as_str().unwrap().contains(field), "{unknown}");
    }
    // Nor for another branch than it was reviewed for.
    hub.pulls(&[retargeted()]);
    let elsewhere = result(&hub, approval()).await;
    assert_eq!(elsewhere["status"], "outdated");
    assert!(elsewhere["reason"].as_str().unwrap().contains("main now, not staging"), "{elsewhere}");
    assert!(hub.writes().await.is_empty());
}

#[tokio::test]
async fn an_approval_that_a_change_overtook_is_taken_back() {
    for change in [moved(), retargeted()] {
        let hub = hub().await;
        hub.api.when(&format!("POST {REPO}/pulls/7/reviews"), &format!("GET {REPO}/pulls/7"), 200, change);
        let outcome = result(&hub, approval()).await;
        assert_eq!((&outcome["status"], &outcome["approved"]), (&json!("outdated"), &json!(false)), "{outcome}");
        assert_eq!(hub.api.calls(&format!("PUT {REPO}/pulls/7/reviews/5/dismissals")).await.len(), 1);
    }
}

/// A process that died after the approval still notices the push.
#[tokio::test]
async fn a_replay_posts_no_second_review_and_checks_the_head_again() {
    let hub = hub().await;
    let node = node(&hub, approval()).unwrap();
    done(run(&node, state()).await);
    hub.pulls(&[moved()]);
    let replay = carrier_graph::NodeContext { recovered: true, ..context(state()) };
    let outcome = done(node.run(replay).await)["step"]["result"].clone();
    assert_eq!(outcome["status"], "outdated");
    assert_eq!(hub.api.calls(&format!("POST {REPO}/pulls/7/reviews")).await.len(), 1);
    assert_eq!(hub.api.calls(&format!("PUT {REPO}/pulls/7/reviews/5/dismissals")).await.len(), 1);
}

#[tokio::test]
async fn carriers_own_pull_request_gets_a_comment_instead() {
    let hub = hub().await;
    hub.api
        .on(&format!("POST {REPO}/pulls/7/reviews"), 422, json!({"message": "Can not approve your own pull request"}))
        .then(&format!("POST {REPO}/pulls/7/reviews"), 200, json!({"id": 6}));
    let outcome = result(&hub, approval()).await;
    assert_eq!((&outcome["status"], &outcome["approved"]), (&json!("posted"), &json!(false)));
}

/// GitHub counts the approval of an App only for pull requests of others, so
/// another App can approve what carrier's main one opened.
#[tokio::test]
async fn an_app_of_its_own_can_give_the_reviews() {
    let hub = Hub::with_named_app("approvals").await;
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([]));
    hub.api.on(&format!("POST {REPO}/pulls/7/reviews"), 200, json!({"id": 5}));
    let approval = with(approval(), json!({"app": "approvals"}));
    // It lacks the permission: the main App does not step in.
    let why = fatal(run(&node(&hub, approval.clone()).unwrap(), state()).await);
    assert!(why.contains("'approvals'") && why.contains("pull_requests: write"), "{why}");
    assert!(hub.writes().await.is_empty());

    hub.second_app(json!({"pull_requests": "write", "metadata": "read"}));
    assert_eq!(result(&hub, approval).await["approved"], true);
    let asked = hub.api.bodies("POST /app/installations/43/access_tokens").await;
    assert_eq!(asked.last().unwrap()["permissions"], json!({"pull_requests": "write"}));
}

/// The approval that had to wait for the checks comes from the same App.
#[tokio::test]
async fn an_approval_held_back_is_given_by_the_same_app() {
    let hub = Hub::with_named_app("approvals").await;
    hub.second_app(json!({"pull_requests": "write", "metadata": "read"}));
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([]));
    hub.api.on(&format!("POST {REPO}/pulls/7/reviews"), 200, json!({"id": 5}));
    let held = json!({"app": "approvals", "verdict": "comment", "approve_when_ready": "Green now."});
    result(&hub, with(approval(), held)).await;
    let outcome = hub.reconciler().run(carrier_core::Object::new()).await.unwrap();
    assert_eq!(outcome["approved"], 1, "{outcome:?}");
    let posted = hub.api.calls(&format!("POST {REPO}/pulls/7/reviews")).await;
    assert_eq!(posted.len(), 2);
    let review = hub.api.bodies(&format!("POST {REPO}/pulls/7/reviews")).await;
    assert_eq!((&review[1]["event"], &review[1]["body"]), (&json!("APPROVE"), &json!("Green now.")));
    // The main App never asked for a token that may write reviews.
    let main = hub.api.bodies("POST /app/installations/42/access_tokens").await;
    assert!(main.iter().all(|asked| asked["permissions"]["pull_requests"] != "write"), "{main:?}");
}

/// Also what the main App approved before there was another one.
#[tokio::test]
async fn approvals_of_both_apps_are_taken_back() {
    let hub = Hub::with_named_app("approvals").await;
    hub.second_app(json!({"pull_requests": "write", "metadata": "read"}));
    hub.api.on("GET /app", 200, json!({"slug": "carrier-test"})).then(
        "GET /app",
        200,
        json!({"slug": "carrier-approvals"}),
    );
    let by =
        |id: u64, login: &str| json!({"id": id, "user": {"login": login}, "state": "APPROVED", "commit_id": "old"});
    let reviews = json!([by(5, "carrier-test[bot]"), by(6, "carrier-approvals[bot]"), by(8, "ada")]);
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, reviews);
    for id in [5, 6] {
        hub.api.on(&format!("PUT {REPO}/pulls/7/reviews/{id}/dismissals"), 200, json!({}));
    }
    let outcome = result(&hub, json!({"operation": "dismiss_reviews", "app": "approvals"})).await;
    assert_eq!(outcome["dismissed"], json!([5, 6]));
}

fn given(login: &str) -> Value {
    let review = |id: u64, login: &str, state: &str, commit: &str| json!({"id": id, "user": {"login": login}, "state": state, "commit_id": commit});
    json!([
        review(5, login, "APPROVED", "old"),
        review(6, login, "APPROVED", "abc123"),
        review(7, login, "COMMENTED", "old"),
        review(8, "ada", "APPROVED", "old"),
    ])
}

#[tokio::test]
async fn only_carriers_outdated_approvals_are_taken_back() {
    let hub = hub().await;
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, given("carrier-test[bot]"));
    hub.api.on(&format!("PUT {REPO}/pulls/7/reviews/6/dismissals"), 200, json!({}));
    for (step, dismissed) in [
        (json!({}), json!([5])),
        (json!({"expected_base_branch": "{onto}"}), json!([5])),
        // What was approved for another branch says nothing about this one.
        (json!({"expected_base_branch": "scratch"}), json!([5, 6])),
        (json!({"all": true}), json!([5, 6])),
    ] {
        let outcome = result(&hub, with(step.clone(), json!({"operation": "dismiss_reviews"}))).await;
        assert_eq!(outcome["dismissed"], dismissed, "{step}");
    }
    assert_eq!(hub.writes().await.len(), 6);
}

/// Requests for changes of carrier's two Apps and of a person.
async fn blocked() -> Hub {
    let hub = Hub::with_named_app("approvals").await;
    hub.second_app(json!({"pull_requests": "write", "metadata": "read"}));
    hub.api.on("GET /app", 200, json!({"slug": "carrier-test"})).then(
        "GET /app",
        200,
        json!({"slug": "carrier-approvals"}),
    );
    let by = |id: u64, login: &str, commit: &str| json!({"id": id, "user": {"login": login}, "state": "CHANGES_REQUESTED", "commit_id": commit});
    let listed = json!([
        by(5, "carrier-test[bot]", "old"),
        by(6, "carrier-approvals[bot]", "abc123"),
        by(8, "ada", "old"),
        // Somebody at carrier looked again after the review below.
        by(10, "carrier-approvals[bot]", "abc123"),
    ]);
    hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, listed);
    hub.api.on(&format!("POST {REPO}/pulls/7/reviews"), 200, json!({"id": 9}));
    for id in [5, 6] {
        hub.api.on(&format!("PUT {REPO}/pulls/7/reviews/{id}/dismissals"), 200, json!({}));
    }
    hub
}

async fn lifted(hub: &Hub) -> Vec<u64> {
    let mut lifted = Vec::new();
    for id in [5, 6, 8, 10] {
        if !hub.api.calls(&format!("PUT {REPO}/pulls/7/reviews/{id}/dismissals")).await.is_empty() {
            lifted.push(id);
        }
    }
    lifted
}

/// A push, another base branch or the start of a new review does not mean that
/// somebody has looked again.
#[tokio::test]
async fn a_request_for_changes_stays_until_a_review_passed() {
    for step in [json!({}), json!({"all": true}), json!({"expected_base_branch": "scratch"})] {
        let hub = blocked().await;
        let step = with(step, json!({"operation": "dismiss_reviews", "app": "approvals"}));
        assert_eq!(result(&hub, step).await["dismissed"], json!([]));
        assert!(lifted(&hub).await.is_empty());
    }
    for (review, expected) in [
        (json!({}), vec![5, 6]),
        (json!({"verdict": "comment", "approve_when_ready": "Green now."}), vec![5, 6]),
        (json!({"verdict": "comment", "passed": true}), vec![5, 6]),
        (json!({"verdict": "comment"}), vec![]),
        (json!({"verdict": "request_changes"}), vec![]),
    ] {
        let hub = blocked().await;
        let outcome = result(&hub, with(with(approval(), json!({"app": "approvals"})), review.clone())).await;
        assert_eq!((&outcome["status"], lifted(&hub).await), (&json!("posted"), expected), "{review}");
    }
}

/// Carrier's own pull request: the review passed, but GitHub takes no approval.
#[tokio::test]
async fn a_pass_that_cannot_approve_ends_the_block_too() {
    let hub = blocked().await;
    let reviews = format!("POST {REPO}/pulls/7/reviews");
    hub.api.on(&reviews, 422, json!({"message": "own"})).then(&reviews, 200, json!({"id": 9}));
    let outcome = result(&hub, with(approval(), json!({"app": "approvals"}))).await;
    assert_eq!((&outcome["approved"], lifted(&hub).await), (&json!(false), vec![5, 6]));
}

/// Nobody has looked at the commit that came while the review was posted.
#[tokio::test]
async fn a_push_right_after_the_review_keeps_the_block() {
    let hub = blocked().await;
    hub.api.when(&format!("POST {REPO}/pulls/7/reviews"), &format!("GET {REPO}/pulls/7"), 200, moved());
    let held = json!({"app": "approvals", "verdict": "comment", "approve_when_ready": "Green now."});
    result(&hub, with(approval(), held)).await;
    assert!(lifted(&hub).await.is_empty());
}

/// `GITHUB_APP_SLUG` is optional, and a typing error in it must not make
/// carrier overlook its own approvals.
#[tokio::test]
async fn carriers_reviews_are_found_by_the_name_github_knows() {
    for configured in ["", "carier-tset"] {
        let hub = hub().await;
        let app = crate::github::GitHubSettingsRequest { app_slug: Some(configured.into()), ..hub.app() };
        hub.github.save(&app, None).await.unwrap();
        hub.api.on(&format!("GET {REPO}/pulls/7/reviews"), 200, given("carrier-test[bot]"));
        let outcome = result(&hub, json!({"operation": "dismiss_reviews"})).await;
        assert_eq!(outcome["dismissed"], json!([5]), "{configured}");
    }
    // GitHub does not answer, and nobody configured a name.
    let hub = hub().await;
    let app = crate::github::GitHubSettingsRequest { app_slug: Some(String::new()), ..hub.app() };
    hub.github.save(&app, None).await.unwrap();
    hub.api.on("GET /app", 500, json!({}));
    let step = node(&hub, json!({"operation": "dismiss_reviews"})).unwrap();
    assert!(matches!(run(&step, state()).await, Err(carrier_graph::NodeError::Transient(_))));
}

#[tokio::test]
async fn an_empty_review_and_a_verdict_from_a_template_are_refused() {
    let hub = hub().await;
    // What people do not see is no review either.
    for nothing in ["{nothing}", "<!-- carrier:reviewed bugs=pass -->\n{nothing}\n\n{nothing}"] {
        let nothing = node(&hub, with(approval(), json!({"text": nothing}))).unwrap();
        assert!(fatal(run(&nothing, state()).await).contains("non-empty text"));
    }
    for bad in [
        with(approval(), json!({"verdict": "{verdict}"})),
        with(approval(), json!({"verdict": null})),
        with(approval(), json!({"expected_head_sha": null})),
        with(approval(), json!({"expected_base_branch": null})),
        with(approval(), json!({"approve_when_ready": "Fine."})),
        with(approval(), json!({"all": true})),
        with(approval(), json!({"passed": true})),
        with(approval(), json!({"app": "{app}"})),
        json!({"operation": "comment", "text": "x", "verdict": "approve"}),
    ] {
        assert!(node(&hub, bad.clone()).is_err(), "{bad}");
    }
    assert!(hub.writes().await.is_empty());
}
