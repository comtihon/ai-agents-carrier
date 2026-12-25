use std::sync::Arc;

use carrier_core::model::RunStatus;
use carrier_core::{json, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};

use crate::github::events::{EventKind, GitHubEvent};
use crate::github::fixture::{fork_update, pull, with, Hub, REPO, SECOND};
use crate::github::GitHubStep;
use crate::testing::{build, context, done, fatal};

const TARGET: &str = "PATCH /repos/acme/api/git/refs/heads/staging";
const OPEN: &str = "POST /repos/acme/api/pulls";
const REFS: &str = "POST /repos/acme/api/git/refs";

fn try_node(hub: &Hub, changes: Value) -> carrier_core::Result<Arc<dyn Node>> {
    let step = json!({"id": "forks", "type": "github", "operation": "sync_forks", "workflow_id": "fix",
        "brief": "{fork.repo} gets {upstream.repo} {upstream.name}"});
    let kind = GitHubStep::new(hub.github.clone(), hub.effects.clone()).starting_runs(hub.router.clone());
    build(&kind, with(step, changes), json!([]))
}

type Outcome = Result<NodeOutcome, NodeError>;

async fn look(hub: &Hub, changes: Value, scratch: Option<Value>) -> Outcome {
    try_node(hub, changes).unwrap().run(NodeContext { scratch, ..context(json!({})) }).await
}

/// The scratch of a step that waits for runs.
fn waiting(outcome: Outcome) -> Value {
    let Ok(NodeOutcome::Again { scratch, .. }) = outcome else { panic!("not waiting: {outcome:?}") };
    scratch
}

/// `[repo, state]` of every fork.
fn states(outcome: Outcome) -> Value {
    let forks = done(outcome)["forks"]["result"]["forks"].clone();
    forks.as_array().unwrap().iter().map(|fork| json!([fork["repo"], fork["state"]])).collect::<Vec<_>>().into()
}

async fn pass(hub: &Hub, changes: Value) -> Value {
    states(look(hub, changes, None).await)
}

fn labelled(labels: &[&str]) -> Value {
    let labels: Vec<Value> = labels.iter().map(|name| json!({"name": name})).collect();
    with(fork_update(), json!({"labels": labels}))
}

impl Hub {
    async fn forked() -> Self {
        let hub = Self::start().await;
        hub.fork();
        hub
    }

    /// Every run started so far ended like this.
    fn ended(&self, status: RunStatus) {
        self.starter.runs.0.lock().unwrap().iter_mut().for_each(|run| run.status = status);
    }

    /// The fork has nothing upstream did not have.
    fn without_changes(&self) {
        self.api.on(&format!("GET {REPO}/git/commits/tip"), 200, json!({"tree": {"sha": "lasttree"}}));
    }
}

#[tokio::test]
async fn without_anything_new_nothing_happens() {
    let hub = Hub::forked().await;
    hub.compared("abc123", "tip", 0);
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "up_to_date"]]));
    assert!(hub.started().is_empty() && hub.writes().await.is_empty());
}

#[tokio::test]
async fn new_commits_get_a_pull_request_and_one_run() {
    let hub = Hub::forked().await;
    let scratch = waiting(look(&hub, json!({}), None).await);
    let branch = json!({"ref": "refs/heads/carrier/upstream-sync-abc123", "sha": "abc123"});
    assert_eq!(hub.api.bodies(REFS).await, [branch]);
    let opened = &hub.api.bodies(OPEN).await[0];
    assert_eq!((&opened["head"], &opened["base"]), (&json!("carrier/upstream-sync-abc123"), &json!("staging")));
    let request = hub.starter.requests().remove(0);
    let event = &request.state["trigger_payload"];
    assert_eq!((request.workflow_id.as_str(), &event["pr_number"]), ("fix", &json!(7)));
    assert_eq!(
        (&event["brief"], &event["upstream"]["sha"]),
        (&json!("acme/api gets upstream/api main"), &json!("abc123"))
    );

    // It waits for the run, and starts no other meanwhile.
    let scratch = waiting(look(&hub, json!({}), Some(scratch)).await);
    hub.update(fork_update());
    waiting(look(&hub, json!({}), None).await);
    assert_eq!(hub.started().len(), 1);

    hub.ended(RunStatus::Completed);
    hub.compared("abc123", "tip", 0);
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "updated"]]));
}

#[tokio::test]
async fn what_was_decided_costs_nothing_until_something_changes() {
    let hub = Hub::forked().await;
    let scratch = waiting(look(&hub, json!({}), None).await);
    hub.ended(RunStatus::Completed);
    hub.update(labelled(&["carrier-needs-human"]));
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "needs_person"]]));
    let writes = hub.writes().await.len();
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "needs_person"]]));
    assert_eq!((hub.started().len(), hub.writes().await.len()), (1, writes));

    // Upstream goes on: the same pull request gets it, and a new run.
    hub.api
        .on("GET /repos/upstream/api/git/ref/heads/main", 200, json!({"object": {"sha": "def456"}}))
        .on(&format!("POST {REPO}/merges"), 201, json!({"sha": "m"}))
        .on(&format!("DELETE {REPO}/issues/7/labels/carrier%2Dneeds%2Dhuman"), 200, json!([]));
    hub.compared("def456", "tip", 4);
    hub.compared("def456", "abc123", 1);
    waiting(look(&hub, json!({}), None).await);
    let merge = &hub.api.bodies(&format!("POST {REPO}/merges")).await[0];
    assert_eq!((&merge["base"], &merge["head"]), (&json!("carrier/upstream-sync-abc123"), &json!("def456")));
    assert_eq!((hub.started().len(), hub.api.bodies(OPEN).await.len()), (2, 1));
}

#[tokio::test]
async fn an_approved_update_waits_for_its_merge() {
    let hub = Hub::forked().await;
    hub.update(labelled(&["carrier-approved"]));
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "ready"]]));
    assert!(hub.started().is_empty() && hub.writes().await.is_empty());
    // Somebody pushed to the fork, and it conflicts now.
    hub.update(with(labelled(&["carrier-approved"]), json!({"mergeable": false})));
    waiting(look(&hub, json!({}), None).await);
}

#[tokio::test]
async fn a_run_that_breaks_off_is_tried_a_few_times() {
    let hub = Hub::forked().await;
    for _ in 0..3 {
        let scratch = waiting(look(&hub, json!({}), None).await);
        hub.update(fork_update());
        hub.ended(RunStatus::Failed);
        let error = fatal(look(&hub, json!({}), Some(scratch)).await);
        assert!(error.contains("acme/api its run did not complete"), "{error}");
    }
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "needs_person"]]));
    assert_eq!(hub.started().len(), 3);
}

#[tokio::test]
async fn a_pull_request_somebody_closed_is_not_opened_again() {
    let hub = Hub::forked().await;
    let closed = with(fork_update(), json!({"state": "closed", "merged_at": null}));
    let query = "state=closed&head=acme%3Acarrier%2Fupstream%2Dsync%2Dabc123";
    hub.api.on(&format!("GET {REPO}/pulls?{query}"), 200, json!([closed]));
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "declined"]]));
    assert!(hub.writes().await.is_empty());
}

#[tokio::test]
async fn closing_the_pull_request_during_the_run_is_an_answer() {
    let hub = Hub::forked().await;
    let scratch = waiting(look(&hub, json!({}), None).await);
    hub.ended(RunStatus::Cancelled);
    hub.update(with(fork_update(), json!({"state": "closed"})));
    assert_eq!(states(look(&hub, json!({}), Some(scratch)).await), json!([["acme/api", "declined"]]));
}

#[tokio::test]
async fn a_pull_request_nobody_merges_stops_costing_tokens() {
    let hub = Hub::forked().await;
    hub.compared("tip", "abc123", 1);
    for night in 0..12 {
        // Somebody pushes to the fork every day.
        let target = format!("tip{night}");
        hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": target}})).on(
            &format!("GET {REPO}/git/commits/{target}"),
            200,
            json!({"tree": {"sha": "tiptree"}}),
        );
        hub.compared("abc123", &target, 3);
        look(&hub, json!({}), None).await.unwrap();
        hub.update(fork_update());
        hub.ended(RunStatus::Completed);
    }
    assert_eq!(hub.started().len(), 10);
}

#[tokio::test]
async fn branches_of_merged_updates_are_removed() {
    let hub = Hub::forked().await;
    let refs = json!([
        {"ref": "refs/heads/carrier/upstream-sync-old", "object": {"sha": "merged"}},
        {"ref": "refs/heads/carrier/upstream-sync-lost", "object": {"sha": "unmerged"}},
    ]);
    hub.api.on(&format!("GET {REPO}/git/matching-refs/heads/carrier/upstream%2Dsync%2D"), 200, refs).on(
        &format!("DELETE {REPO}/git/refs/heads/carrier/upstream%2Dsync%2Dold"),
        204,
        Value::Null,
    );
    hub.compared("merged", "tip", 0);
    hub.compared("unmerged", "tip", 2);
    waiting(look(&hub, json!({}), None).await);
    assert_eq!(hub.api.calls("DELETE").await.len(), 1);
}

#[tokio::test]
async fn forks_are_found_or_listed() {
    let hub = Hub::forked().await;
    hub.without_changes();
    assert_eq!(pass(&hub, json!({})).await, json!([["acme/api", "skipped"]]));
    let except = json!({"mode": "except", "repositories": ["ACME/api"]});
    assert_eq!(pass(&hub, except).await, json!([]));
    assert!(hub.writes().await.is_empty());

    // Listed: nothing can be lost, so no agent has to look.
    let only = json!({"mode": "only", "repositories": ["acme/api"]});
    hub.api.on(&format!("POST {REPO}/merges"), 201, json!({}));
    assert_eq!(pass(&hub, only.clone()).await, json!([["acme/api", "updated"]]));
    assert_eq!(hub.api.bodies(&format!("POST {REPO}/merges")).await[0]["base"], "staging");
    hub.api.on(
        &format!("GET {REPO}/compare/abc123...tip"),
        200,
        json!({"behind_by": 3, "merge_base_commit": {"sha": "tip"}}),
    );
    pass(&hub, only.clone()).await;
    assert_eq!(hub.api.bodies(TARGET).await, [json!({"sha": "abc123", "force": false})]);

    // Carrier does not write to a protected branch.
    hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": true})).on(
        &format!("POST {REPO}/issues/7/labels"),
        200,
        json!([]),
    );
    assert_eq!(pass(&hub, only).await, json!([["acme/api", "ready"]]));
    let labels = hub.api.bodies(&format!("POST {REPO}/issues/7/labels")).await;
    assert_eq!((labels, hub.api.bodies(TARGET).await.len()), (vec![json!({"labels": ["carrier-approved"]})], 1));
    assert!(hub.started().is_empty());
}

#[tokio::test]
async fn one_fork_that_fails_does_not_stop_the_others() {
    let hub = Hub::forked().await;
    hub.connect(42, "acme", &["acme/api", "acme/web"]).await;
    hub.api.on("GET /repos/acme/web", 200, json!({"fork": false}));
    hub.compared("abc123", "tip", 0);
    let listed = json!({"mode": "only", "repositories": ["acme/web", "acme/api"]});
    let error = fatal(look(&hub, listed.clone(), None).await);
    assert!(error.contains("1 not updated: acme/web it is not a fork"), "{error}");
    let outcome = look(&hub, with(listed, json!({"ignore_errors": true})), None).await;
    let Ok(NodeOutcome::SoftFailed { update, .. }) = outcome else { panic!("{outcome:?}") };
    assert_eq!(update["forks"]["result"]["forks"][1]["state"], "up_to_date");
}

#[tokio::test]
async fn only_a_few_forks_are_worked_on_at_a_time() {
    let hub = Hub::forked().await;
    hub.connect(42, "acme", &["acme/api", "acme/web"]).await;
    let web = "/repos/acme/web";
    let staging = "GET /repos/acme/web/git/ref/heads/staging";
    let view = json!({"fork": true, "default_branch": "staging", "parent": {"full_name": "upstream/api", "default_branch": "main"}});
    hub.api.on(&format!("GET {web}"), 200, view).on(staging, 200, json!({"object": {"sha": "abc123"}})).on(
        &format!("GET {web}/compare/abc123...abc123"),
        200,
        json!({"behind_by": 0, "merge_base_commit": {"sha": "abc123"}}),
    );
    let one = json!({"mode": "only", "repositories": ["acme/api", "acme/web"], "max_parallel": 1});
    let scratch = waiting(look(&hub, one.clone(), None).await);
    let scratch = waiting(look(&hub, one.clone(), Some(scratch)).await);
    assert!(hub.api.calls(&format!("GET {web}")).await.is_empty());
    hub.ended(RunStatus::Completed);
    hub.compared("abc123", "tip", 0);
    let expected = json!([["acme/api", "updated"], ["acme/web", "up_to_date"]]);
    assert_eq!(states(look(&hub, one, Some(scratch)).await), expected);
}

#[tokio::test]
async fn branches_and_releases_can_be_chosen() {
    let hub = Hub::forked().await;
    hub.api.on("GET /repos/upstream/api/releases/latest", 200, json!({"tag_name": "v2.0"})).on(
        "GET /repos/upstream/api/commits/v2%2E0",
        200,
        json!({"sha": "abc123"}),
    );
    let release = json!({"settings": {"Acme/Api": {"follow": "release"}}});
    waiting(look(&hub, release.clone(), None).await);
    assert_eq!(hub.api.bodies(OPEN).await[0]["title"], "Merge v2.0 of upstream/api");
    hub.api.on("GET /repos/upstream/api/releases/latest", 404, json!({}));
    assert!(fatal(look(&hub, release, None).await).contains("not find the latest release of upstream/api"));
    let missing = json!({"settings": {"acme/api": {"upstream": "develop"}}});
    assert!(fatal(look(&hub, missing, None).await).contains("upstream/api (develop)"));
}

#[tokio::test]
async fn workflow_files_of_upstream_come_with_the_other_app() {
    let hub = Hub::with_second_app().await;
    hub.fork();
    let ci = |content| [("a", "100644", "1\n"), (".github/workflows/ci.yml", "100644", content)];
    hub.diverged(&ci("1"), &ci("2"), &ci("1"));
    hub.update(fork_update());
    hub.api.on(&format!("GET {REPO}/pulls"), 200, json!([])).on(REFS, 403, json!({})).then(REFS, 201, json!({}));
    waiting(look(&hub, json!({"mode": "auto", "fallback_app": SECOND}), None).await);
    assert_eq!(hub.writers().await, ["ghs_inst42", "ghs_inst43", "ghs_inst42"]);

    // GitHub does not list all files of a large repository: nothing is assumed.
    let hub = Hub::with_second_app().await;
    hub.fork();
    hub.api.on(REFS, 403, json!({"message": "refusing"}));
    for tree in ["lasttree", "abc123tree", "tiptree"] {
        hub.api.on(&format!("GET {REPO}/git/trees/{tree}"), 200, json!({"truncated": true, "tree": []}));
    }
    assert!(fatal(look(&hub, json!({"fallback_app": SECOND}), None).await).contains("HTTP 403"));
    assert_eq!(hub.writers().await, ["ghs_inst42"]);

    // Without it nothing is half done.
    let hub = Hub::forked().await;
    hub.api.on(REFS, 403, json!({"message": "refusing"}));
    assert!(fatal(look(&hub, json!({}), None).await).contains("HTTP 403"));
    assert!(hub.api.bodies(OPEN).await.is_empty() && hub.started().is_empty());
}

#[tokio::test]
async fn a_step_that_makes_no_sense_is_refused() {
    let hub = Hub::start().await;
    for (bad, why) in [
        (json!({"workflow_id": " "}), "workflow_id is needed"),
        (json!({"max_parallel": 0}), "from 1 to 10"),
        (json!({"wait_seconds": 1e9}), "at most 72000"),
        (json!({"mode": "some"}), "unknown variant"),
        (json!({"repositories": ["api"]}), "not an owner/name"),
        (json!({"settings": {"acme/api": {"branch": "x"}}}), "unknown field"),
    ] {
        let error = try_node(&hub, bad).err().unwrap().to_string();
        assert!(error.contains(why), "{why}: {error}");
    }
}

/// Its run is started here; a second workflow must not work on the same branch.
#[tokio::test]
async fn no_rule_is_about_these_pull_requests() {
    let hub = Hub::forked().await;
    let rule = json!({"name": "r", "events": ["pull_request"], "action": "workflow", "workflow_id": "review"});
    hub.policy(json!({"rules": [rule]})).await;
    let event = |pr: Value| {
        json!({"action": "opened", "installation": {"id": 42},
        "repository": {"full_name": "acme/api"}, "pull_request": pr})
    };
    hub.deliver("pull_request", "1", &event(fork_update())).await;
    assert!(hub.started().is_empty());
    // The name of the branch is nothing to rely on.
    let mut foreign = fork_update();
    foreign["head"]["repo"]["full_name"] = json!("evil/api");
    hub.update(foreign.clone());
    hub.deliver("pull_request", "2", &event(foreign)).await;
    assert_eq!(hub.started(), ["review"]);
    let mut unread = GitHubEvent::new(EventKind::CheckRun, "acme/api");
    (unread.pr_number, unread.head_branch) = (Some(7), "carrier/upstream-sync-x".into());
    assert!(!super::is_fork_update(&unread) && super::may_be_fork_update(&unread));
}

fn forward(hub: &Hub, changes: Value) -> Arc<dyn Node> {
    let step = json!({"id": "step", "type": "github", "operation": "forward_base", "expected_head_sha": "abc123"});
    build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), with(step, changes), json!([])).unwrap()
}

async fn forwarded(hub: &Hub, changes: Value) -> Value {
    let state = json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}});
    done(forward(hub, changes).run(context(state)).await)["step"]["result"]["status"].clone()
}

#[tokio::test]
async fn the_target_only_moves_forward_to_what_was_validated() {
    let hub = Hub::forked().await;
    hub.compared("tip", "abc123", 0);
    assert_eq!(forwarded(&hub, json!({})).await, "moved");
    assert_eq!(hub.api.bodies(TARGET).await, [json!({"sha": "abc123", "force": false})]);
    // Somebody was faster, before or after it was looked at.
    hub.api.on(TARGET, 422, json!({"message": "Update is not a fast forward"}));
    assert_eq!(forwarded(&hub, json!({})).await, "outdated");
    hub.compared("tip", "abc123", 1);
    assert_eq!(forwarded(&hub, json!({})).await, "outdated");
    assert_eq!(forwarded(&hub, json!({"expected_head_sha": "other"})).await, "outdated");
    assert_eq!(hub.api.bodies(TARGET).await.len(), 2);
}

#[tokio::test]
async fn carrier_writes_to_no_protected_target_and_moves_nothing_else() {
    let hub = Hub::forked().await;
    hub.compared("tip", "abc123", 0);
    hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": true}));
    assert_eq!(forwarded(&hub, json!({})).await, "protected");
    for branch in ["main", "master"] {
        let base = json!({"ref": branch, "repo": {"full_name": "acme/api"}});
        hub.update(with(fork_update(), json!({"base": base})));
        assert_eq!(forwarded(&hub, json!({})).await, "protected");
    }
    // Anybody's pull request, closed ones, and branches of others.
    hub.api.on(&format!("GET {REPO}/branches/staging"), 200, json!({"protected": false}));
    let mut foreign = fork_update();
    foreign["head"]["repo"]["full_name"] = json!("evil/api");
    for pr in [pull(), foreign, with(fork_update(), json!({"state": "closed"}))] {
        hub.update(pr);
        assert_eq!(forwarded(&hub, json!({})).await, "refused");
    }
    assert!(hub.writes().await.is_empty());
}
