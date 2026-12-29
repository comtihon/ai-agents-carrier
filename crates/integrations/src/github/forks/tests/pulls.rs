//! What happens to the pull request, and when.

use super::*;
use crate::github::forks::runs::REMEMBER;
use crate::testing::Starter;
use carrier_core::Error;

const UNAPPROVE: &str = "DELETE /repos/acme/api/issues/7/labels/carrier%2Dapproved";
const LABELS: &str = "POST /repos/acme/api/issues/7/labels";
const COMMENTS: &str = "POST /repos/acme/api/issues/7/comments";
const PULL: &str = "PATCH /repos/acme/api/pulls/7";

/// What a run writes down when it approves.
fn record(head: &str, base: &str) -> Value {
    json!({"user": {"login": "carrier-test[bot]"}, "created_at": "t", "updated_at": "t",
        "body": format!("<!-- carrier:approved head={head} base={base} -->\n…")})
}

impl Hub {
    /// A run approved the pull request, which contains the fork's branch.
    async fn approved() -> Self {
        let hub = Self::forked().await;
        hub.api.on(UNAPPROVE, 200, json!([])).on(COMMENTS, 201, json!({}));
        hub.api.on(&COMMENTS.replace("POST", "GET"), 200, json!([record("abc123", "staging")]));
        let scratch = waiting(look(&hub, json!({}), None).await);
        hub.ended(RunStatus::Completed);
        hub.compared("tip", "abc123", 0);
        hub.update(labelled(&["carrier-approved"]));
        assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "ready"]]));
        hub
    }

    /// Its head is `sha`, which has everything of upstream and the fork.
    fn pushed(&self, sha: &str, labels: &[&str]) {
        let mut pr = labelled(labels);
        pr["head"]["sha"] = json!(sha);
        self.update(pr);
        self.files(sha, &[("a", "100644", "5")]);
        self.checks(sha, json!([]));
        self.compared("abc123", sha, 0);
        self.compared("tip", sha, 0);
    }
}

#[tokio::test]
async fn an_approval_is_about_one_commit_and_one_state_of_the_fork() {
    let hub = Hub::approved().await;
    let writes = hub.writes().await.len();
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "ready"]]));
    assert_eq!((hub.started().len(), hub.writes().await.len()), (1, writes));

    // Somebody pushed to the branch.
    hub.pushed("pushed", &["carrier-approved"]);
    waiting(look(&hub, json!({}), None).await);
    assert_eq!((hub.started().len(), hub.api.calls(UNAPPROVE).await.len()), (2, 1));

    // Somebody pushed to the fork, even if GitHub could still merge.
    let hub = Hub::approved().await;
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "newer"}}));
    hub.files("newer", &[("a", "100644", "5")]);
    hub.compared("abc123", "newer", 3);
    waiting(look(&hub, json!({}), None).await);
    assert_eq!((hub.started().len(), hub.api.calls(UNAPPROVE).await.len()), (2, 1));

    // Nobody but carrier says which commit is approved.
    let hub = Hub::forked().await;
    hub.api.on(UNAPPROVE, 200, json!([]));
    hub.update(labelled(&["carrier-approved"]));
    waiting(look(&hub, json!({}), None).await);
    assert_eq!(hub.started().len(), 1);
}

/// The label stays when somebody pushes; the record is about one commit.
#[tokio::test]
async fn a_push_right_after_the_approval_is_not_taken_for_what_was_approved() {
    let listed = COMMENTS.replace("POST", "GET");
    let hub = Hub::forked().await;
    hub.api.on(&listed, 200, json!([record("abc123", "staging")])).on(UNAPPROVE, 200, json!([]));
    let scratch = waiting(look(&hub, json!({}), None).await);
    hub.ended(RunStatus::Completed);
    hub.pushed("pushed", &["carrier-approved"]);
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "skipped"]]));
    // Nothing holds the new commit for decided: the next pass takes the label away and validates it.
    waiting(look(&hub, json!({}), None).await);
    assert_eq!((hub.started().len(), hub.api.calls(UNAPPROVE).await.len()), (2, 1));

    // The same commit, but validated for another branch.
    let hub = Hub::forked().await;
    hub.api.on(&listed, 200, json!([record("abc123", "main")]));
    let scratch = waiting(look(&hub, json!({}), None).await);
    hub.ended(RunStatus::Completed);
    hub.compared("tip", "abc123", 0);
    hub.update(labelled(&["carrier-approved"]));
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "skipped"]]));
}

/// Approved before carrier wrote records: nobody knows what was validated.
#[tokio::test]
async fn an_approval_without_a_record_stays_one_and_says_so() {
    let hub = Hub::approved().await;
    hub.api.on(&COMMENTS.replace("POST", "GET"), 200, json!([]));
    let fork = done(look(&hub, json!({}), None).await)["forks"]["result"]["forks"][0].clone();
    assert_eq!(fork["state"], "ready");
    assert!(fork["reason"].as_str().unwrap().contains("without naming the commit"), "{fork}");
    assert!(hub.api.calls(COMMENTS).await.is_empty());
}

#[tokio::test]
async fn an_approval_that_misses_the_forks_latest_commit_does_not_count() {
    let hub = Hub::forked().await;
    let scratch = waiting(look(&hub, json!({}), None).await);
    hub.ended(RunStatus::Completed);
    hub.compared("tip", "abc123", 1);
    hub.update(labelled(&["carrier-approved"]));
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "skipped"]]));
}

#[tokio::test]
async fn an_approval_is_gone_before_anything_joins_it() {
    let hub = Hub::approved().await;
    hub.upstream("def456", "4");
    waiting(look(&hub, json!({}), None).await);
    let writes = hub.writes().await;
    let at = |call: &str| writes.iter().position(|write| write == call);
    assert!(at(UNAPPROVE).is_some() && at(UNAPPROVE) < at(SYNCED), "{writes:?}");

    // Nothing is written that no run would validate.
    let hub = Hub::approved().await;
    for run in 2..=10 {
        assert!(hub.router.github.claims.claim(&format!("fork:acme/api:7:{run}"), REMEMBER).await.unwrap());
    }
    let writes = hub.writes().await.len();
    hub.upstream("def456", "4");
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "needs_person"]]));
    assert_eq!(hub.writes().await.len(), writes);
}

#[tokio::test]
async fn a_start_that_fails_uses_nothing_up() {
    let hub = Hub::approved().await;
    hub.upstream("def456", "4");
    let refuse = |starter: &Starter, error: Option<Error>| *starter.refuse.lock().unwrap() = error;
    refuse(&hub.starter, Some(Error::Conflict("the workflow is switched off".into())));
    for _ in 0..12 {
        let error = fatal(look(&hub, json!({}), None).await);
        assert!(error.contains("cannot be started"), "{error}");
        // It has upstream's commit now, and no approval any more.
        hub.compared("def456", "abc123", 0);
        hub.update(fork_update());
    }
    refuse(&hub.starter, None);
    waiting(look(&hub, json!({}), None).await);
    assert_eq!(hub.started().len(), 2);
}

/// Nobody would finish the pull request.
#[tokio::test]
async fn nothing_is_written_while_the_workflow_that_goes_on_is_switched_off() {
    let hub = Hub::forked().await;
    *hub.starter.refuse.lock().unwrap() = Some(Error::Conflict("the workflow is switched off".into()));
    for _ in 0..2 {
        let error = fatal(look(&hub, json!({}), None).await);
        assert!(error.contains("'fix' cannot be started"), "{error}");
    }
    assert!(hub.writes().await.is_empty());
    *hub.starter.refuse.lock().unwrap() = None;
    waiting(look(&hub, json!({}), None).await);
    assert_eq!(hub.started().len(), 1);
}

#[tokio::test]
async fn a_conflict_with_the_open_pull_request_starts_a_new_one() {
    let hub = Hub::approved().await;
    hub.upstream("def456", "4");
    // The fork went into the branch, and has something else at the same place.
    hub.compared("def456", "abc123", 1);
    let second = |labels: Value| {
        let head = json!({"ref": "carrier/upstream-sync-def456", "sha": "def456", "repo": {"full_name": "acme/api"}});
        with(fork_update(), json!({"number": 8, "head": head, "labels": labels}))
    };
    hub.api.on(OPEN, 201, second(json!([])));
    waiting(look(&hub, json!({}), None).await);
    let opened = hub.api.bodies(OPEN).await;
    assert_eq!(opened[1]["head"], "carrier/upstream-sync-def456");
    assert!(opened[1]["body"].as_str().unwrap().contains("This replaces #7"), "{opened:?}");
    assert_eq!(hub.api.bodies(PULL).await, [json!({"state": "closed"})]);
    assert!(hub.api.bodies(COMMENTS).await[0]["body"].as_str().unwrap().contains("starts again in #8"));
    assert_eq!(hub.started().len(), 2);
    // The run of the first one counts.
    assert!(hub.router.github.claims.is_held("fork:acme/api:8:2").await.unwrap());
    // Broken off before the old one was closed: it is closed the next time.
    hub.pulls(&[fork_update(), second(json!([]))]);
    waiting(look(&hub, json!({}), None).await);
    assert_eq!((hub.api.bodies(PULL).await.len(), hub.started().len()), (2, 2));
}

#[tokio::test]
async fn only_upstreams_own_commit_is_approved_without_a_look() {
    let only = || json!({"mode": "only", "repositories": ["acme/api"]});
    let hub = Hub::forked().await;
    hub.without_changes();
    hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": true})).on(LABELS, 200, json!([]));
    hub.api.on(COMMENTS, 201, json!({}));
    assert_eq!(pass(&hub, only()).await, json!([["acme/api", "ready"]]));
    assert_eq!(hub.api.calls(LABELS).await.len(), 1);
    let said = hub.api.bodies(COMMENTS).await[0]["body"].as_str().unwrap().to_owned();
    assert!(said.starts_with("<!-- carrier:approved head=abc123 base=staging -->\n"), "{said}");
    // A person took the label away.
    hub.update(fork_update());
    assert_eq!(pass(&hub, only()).await, json!([["acme/api", "needs_person"]]));
    // Somebody pushed something that contains upstream's commit.
    hub.api.on(UNAPPROVE, 200, json!([]));
    hub.pushed("pushed", &["carrier-approved"]);
    assert!(hub.started().is_empty());
    waiting(look(&hub, only(), None).await);
    assert_eq!((hub.api.calls(LABELS).await.len(), hub.api.calls(UNAPPROVE).await.len()), (1, 1));
    assert_eq!(hub.started().len(), 1);
}

#[tokio::test]
async fn a_person_learns_once_that_red_checks_stop_the_merge() {
    let hub = Hub::forked().await;
    hub.api.on(COMMENTS, 201, json!({}));
    let scratch = waiting(look(&hub, json!({}), None).await);
    hub.ended(RunStatus::Completed);
    hub.compared("tip", "abc123", 0);
    hub.checks("abc123", json!([check("deploy", "failure"), check("test", "success")]));
    hub.update(labelled(&["carrier-approved"]));
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "ready"]]));
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "ready"]]));
    let comments = hub.api.bodies(COMMENTS).await;
    assert_eq!(comments.len(), 1);
    let said = comments[0]["body"].as_str().unwrap();
    assert!(said.contains("`deploy`") && !said.contains("`test`"), "{said}");
}

#[tokio::test]
async fn a_rate_limit_stops_the_pass_and_fails_no_fork() {
    let hub = Hub::forked().await;
    hub.connect(42, "acme", &["acme/api", "acme/web"]).await;
    let limit = json!({"message": "You have exceeded a secondary rate limit"});
    hub.api.on(&format!("GET {REPO}"), 403, limit);
    let both = json!({"mode": "only", "repositories": ["acme/api", "acme/web"], "poll_seconds": 1});
    let Ok(NodeOutcome::Again { scratch, after, .. }) = look(&hub, both.clone(), None).await else { panic!() };
    assert!(after.as_secs() > 50, "{after:?}");
    assert!(hub.api.calls("GET /repos/acme/web").await.is_empty());
    hub.api.on(&format!("GET {REPO}"), 200, forked_from(2, "upstream/api")).on(
        "GET /repos/acme/web",
        200,
        json!({"fork": false}),
    );
    hub.compared("abc123", "tip", 0);
    let error = fatal(look(&hub, both, Some(scratch)).await);
    assert!(error.contains("1 not updated: acme/web"), "{error}");
}
