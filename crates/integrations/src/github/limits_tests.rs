use std::sync::Arc;

use carrier_core::ports::MaintenanceJob as _;
use carrier_core::step::BuildContext;
use carrier_graph::Node;
use chrono::{TimeDelta, Utc};

use super::*;
use crate::github::apps::Needs;
use crate::github::fixture::{pull, resolve_in, with, Hub, REPO, SECOND};
use crate::github::GitHubStep;
use crate::testing::{done, fatal, run, MemoryRepo};

const NONE: [&str; 0] = [];

fn entry(value: Value) -> AppLimit {
    serde_json::from_value(value).unwrap()
}

fn limits(allow: Value, deny: Value) -> AppLimits {
    serde_json::from_value(json!({"allow": allow, "deny": deny})).unwrap()
}

/// The workflow the steps of these tests are in.
fn workflow() -> WorkflowDefinition {
    serde_json::from_value(json!({"id": "review", "created_at": "2026-12-01T10:00:00.123456Z"})).unwrap()
}

async fn workflows() -> MemoryRepo<WorkflowDefinition> {
    let stored = MemoryRepo::default();
    stored.put(&workflow()).await.unwrap();
    stored
}

async fn limit(hub: &Hub, allow: Value, deny: Value) {
    hub.github.save_app_limits(SECOND, &limits(allow, deny), &workflows().await, None).await.unwrap();
}

/// The App may review and commit; pull request 7 goes into `staging`.
async fn hub() -> Hub {
    let hub = Hub::with_second_app().await;
    hub.second_app(json!({"contents": "write", "workflows": "write", "pull_requests": "write", "metadata": "read"}));
    hub.api
        .on(REPO_VIEW, 200, json!({"full_name": "acme/api", "default_branch": "main"}))
        .on(REVIEWS, 200, json!({"id": 5}))
        .on(&format!("GET {REPO}/pulls/7/reviews"), 200, json!([]))
        .on(COMMENTS, 201, json!({"id": 1}));
    hub
}

const REPO_VIEW: &str = "GET /repos/acme/api";
const REVIEWS: &str = "POST /repos/acme/api/pulls/7/reviews";
const COMMENTS: &str = "POST /repos/acme/api/issues/7/comments";

fn into(base: &str) -> Value {
    with(pull(), json!({"base": {"ref": base, "repo": {"full_name": "acme/api", "default_branch": "main"}}}))
}

fn node_of(hub: &Hub, workflow: &WorkflowDefinition, step: Value) -> Arc<dyn Node> {
    let step = serde_json::from_value(with(json!({"id": "step", "type": "github"}), step)).unwrap();
    let kind = GitHubStep::new(hub.github.clone(), hub.effects.clone());
    carrier_core::step::StepType::build(&kind, &step, &BuildContext { workflow }).unwrap()
}

fn node(hub: &Hub, step: Value) -> Arc<dyn Node> {
    node_of(hub, &workflow(), step)
}

fn state() -> Value {
    json!({"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}})
}

fn comment() -> Value {
    json!({"operation": "comment", "text": "hi", "app": SECOND})
}

fn approval(base: &str) -> Value {
    json!({"operation": "submit_review", "verdict": "approve", "expected_head_sha": "abc123",
           "expected_base_branch": base, "text": "Fine.", "app": SECOND})
}

async fn refused(hub: &Hub, step: Value) -> String {
    let before = hub.writes().await.len();
    let why = fatal(run(&node(hub, step), state()).await);
    assert!(why.contains(&format!("the GitHub App '{SECOND}' may not be used here")), "{why}");
    assert_eq!(hub.writes().await.len(), before, "nothing is written, by no App");
    why
}

// ── the rules ───────────────────────────────────────────────────────────

fn known<'a>(workflow: &'a WorkflowRef, repo: &'a str, base: &str) -> Scene<'a> {
    let bases = Some(base.to_owned()).filter(|base| !base.is_empty()).into_iter().collect();
    Scene { workflow: Some(workflow), repo, full_name: Some(repo.into()), bases, written: None }
}

fn decide(allow: Value, deny: Value, repo: &str, base: &str) -> Option<String> {
    let AppLimits { allow, deny } = limits(allow, deny);
    let review = WorkflowRef::from(&workflow());
    let workflows = [("review".to_owned(), review.clone())].into();
    Limits { allow, deny, workflows }.refusal(&known(&review, repo, base))
}

#[test]
fn deny_wins_over_allow_and_an_empty_allow_list_allows_all() {
    let (terraform, infrastructure) = ("acme/terraform", "acme/infrastructure");
    let main = json!([{"repos": [terraform, infrastructure], "branches": ["main"]}]);
    for (allow, deny, repo, base, is_allowed) in [
        (json!([]), json!([]), terraform, "main", true),
        (json!([]), main.clone(), terraform, "main", false),
        (json!([]), main.clone(), infrastructure, "main", false),
        (json!([]), main.clone(), terraform, "staging", true),
        (json!([]), main.clone(), "acme/api", "main", true),
        (json!([{"repos": ["acme/*"]}]), main.clone(), terraform, "main", false),
        (json!([{"repos": ["acme/*"]}]), main.clone(), terraform, "dev", true),
        (json!([{"repos": ["acme/*"]}]), json!([]), "other/api", "main", false),
        (json!([{"repos": ["acme/api"], "branches": ["release/*"]}]), json!([]), "acme/api", "release/1", true),
        (json!([{"repos": ["acme/api"], "branches": ["release/*"]}]), json!([]), "acme/api", "main", false),
        // One entry fits as a whole, not one field of each.
        (json!([{"repos": ["acme/a"], "branches": ["x"]}, {"repos": ["acme/b"]}]), json!([]), "acme/a", "y", false),
        (json!([{"workflows": ["review"]}]), json!([]), "acme/api", "main", true),
        (json!([{"workflows": ["rev*"]}]), json!([]), "acme/api", "main", true),
        (json!([{"workflows": ["other"]}]), json!([]), "acme/api", "main", false),
        (json!([]), json!([{"workflows": ["re?iew"]}]), "acme/api", "main", false),
        (json!([]), json!([{"workflows": ["other"]}]), "acme/api", "main", true),
        (json!([]), json!([{"workflows": ["other"], "repos": ["acme/api"]}]), "acme/api", "main", true),
        // Case: GitHub's repositories have none, its branches do.
        (json!([]), main.clone(), "Acme/Terraform", "Main", false),
        (json!([{"repos": ["ACME/api"], "branches": ["main"]}]), json!([]), "acme/api", "main", true),
        (json!([{"branches": ["main"]}]), json!([]), "acme/api", "Main", false),
    ] {
        let refusal = decide(allow.clone(), deny.clone(), repo, base);
        assert_eq!(refusal.is_none(), is_allowed, "{allow} {deny} {repo} {base}: {refusal:?}");
    }
}

#[test]
fn what_is_not_known_is_refused_where_a_limit_is_about_it() {
    let review = WorkflowRef::from(&workflow());
    let refusal = |deny: Value, scene: &Scene<'_>| {
        Limits { deny: vec![entry(deny)], ..Limits::default() }.refusal(scene).is_some()
    };
    let no_branch = known(&review, "acme/api", "");
    assert!(refusal(json!({"repos": ["acme/api"], "branches": ["main"]}), &no_branch));
    assert!(!refusal(json!({"repos": ["acme/web"], "branches": ["main"]}), &no_branch));
    let nobody = || Scene { workflow: None, ..known(&review, "acme/api", "main") };
    assert!(refusal(json!({"workflows": ["other"]}), &nobody()));
    assert!(!refusal(json!({"workflows": ["other"], "branches": ["dev"]}), &nobody()));
    // A repository by a name it had before.
    let renamed = Scene { full_name: Some("acme/terraform".into()), ..known(&review, "acme/old", "main") };
    assert!(refusal(json!({"repos": ["acme/terraform"]}), &renamed));
    assert!(refusal(json!({"repos": ["acme/old"]}), &renamed));

    for allow in [json!({"branches": ["*"]}), json!({"workflows": ["*"]})] {
        let limits = Limits { allow: vec![entry(allow)], ..Limits::default() };
        let blind = Scene { workflow: None, bases: Vec::new(), ..known(&review, "acme/api", "") };
        assert!(limits.refusal(&blind).unwrap().contains("an unknown workflow, acme/api, an unknown branch"));
    }
}

/// Whoever may create workflows can take the id of one that was deleted.
#[test]
fn an_allowed_workflow_is_that_one_and_not_the_next_of_its_id() {
    let review = WorkflowRef::from(&workflow());
    let again = WorkflowRef { created_at: Some(Utc::now()), ..review.clone() };
    let unproven = WorkflowRef { created_at: None, ..review.clone() };
    let limits = Limits {
        allow: vec![entry(json!({"workflows": ["review"]}))],
        workflows: [("review".to_owned(), review.clone())].into(),
        ..Limits::default()
    };
    // As a store that keeps milliseconds gives it back.
    let stored = WorkflowRef { created_at: review.created_at.map(|at| at - TimeDelta::microseconds(456)), ..review };
    assert_eq!(limits.refusal(&known(&stored, "acme/api", "main")), None);
    assert!(limits.refusal(&known(&again, "acme/api", "main")).unwrap().contains("which was deleted"));
    assert!(limits.refusal(&known(&unproven, "acme/api", "main")).is_some());
    // One of the deployment, whose file is as old as the container.
    let shipped = |minutes| WorkflowRef {
        id: "review".into(),
        created_at: Some(Utc::now() - TimeDelta::minutes(minutes)),
        readonly: true,
    };
    let limits = Limits { workflows: [("review".to_owned(), shipped(9))].into(), ..limits };
    assert_eq!(limits.refusal(&known(&shipped(1), "acme/api", "main")), None);
    assert!(limits.refusal(&known(&again, "acme/api", "main")).is_some());
}

// ── saving ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_app_has_no_limits_until_somebody_sets_some() {
    let hub = hub().await;
    let shown = || async { json!(hub.github.describe_app(SECOND).await.unwrap())["limits"].clone() };
    assert_eq!(shown().await, json!({"allow": [], "deny": []}));
    done(run(&node(&hub, comment()), state()).await);
    assert_eq!(hub.writers().await, ["ghs_inst43"]);
    // Nobody asks GitHub anything more than before.
    assert!(hub.api.calls(&format!("GET {REPO}/pulls/7")).await.is_empty());

    limit(&hub, json!([]), json!([{"repos": [" acme/api ", "", "acme/api"], "branches": ["main"]}])).await;
    let kept = json!({"workflows": NONE, "repos": ["acme/api"], "branches": ["main"]});
    assert_eq!(shown().await, json!({"allow": [], "deny": [kept]}));
    limit(&hub, json!([]), json!([])).await;
    assert_eq!(shown().await, json!({"allow": [], "deny": []}));
}

/// What an older UI sends knows no limits. Neither do the App's settings.
#[tokio::test]
async fn saving_or_removing_the_app_keeps_its_limits() {
    let hub = hub().await;
    let deny = json!([{"repos": ["acme/api"], "branches": ["staging"]}]);
    limit(&hub, json!([]), deny).await;
    let update =
        serde_json::from_value(json!({"app_id": "55", "kms_key_version": crate::github::fixture::KEY_VERSION}));
    hub.github.save_app(SECOND, &update.unwrap(), None).await.unwrap();
    refused(&hub, comment()).await;
    assert_eq!(hub.github.app_names().await.unwrap(), [SECOND], "limits are no App");
    // The deployment's App is used again, and limited as well.
    hub.github.delete_app(SECOND).await.unwrap();
    refused(&hub, comment()).await;
}

#[tokio::test]
async fn limits_that_make_no_sense_are_not_stored() {
    let hub = hub().await;
    let workflows = workflows().await;
    for (list, why) in [
        (json!([{}]), "names no workflows, repos or branches"),
        (json!([{"repos": [" "]}]), "names no workflows, repos or branches"),
        (json!([{"repos": ["terraform"]}]), "is not owner/name"),
        (json!([{"repos": ["https://github.com/acme/api"]}]), "is not owner/name"),
        (json!([{"branches": ["refs/heads/main"]}]), "without refs/heads/"),
        (json!([{"branches": ["b".repeat(300)]}]), "at most 256 characters"),
    ] {
        for limits in [limits(list.clone(), json!([])), limits(json!([]), list.clone())] {
            let refused = hub.github.save_app_limits(SECOND, &limits, &workflows, None).await;
            assert!(refused.unwrap_err().to_string().contains(why), "{list}");
        }
    }
    let gone = limits(json!([{"workflows": ["gone"]}]), json!([]));
    let refused = hub.github.save_app_limits(SECOND, &gone, &workflows, None).await;
    assert!(refused.unwrap_err().to_string().contains("there is no workflow 'gone'"));
    for name in ["unknown", "main"] {
        assert!(hub.github.save_app_limits(name, &AppLimits::default(), &workflows, None).await.is_err(), "{name}");
    }
    // A typo would make an entry wider than it was meant, a list left out would lift it.
    for bad in [json!({"allow": [{"branch": "main"}], "deny": []}), json!({"allow": []})] {
        assert!(serde_json::from_value::<AppLimits>(bad.clone()).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn unreadable_limits_are_not_no_limits() {
    let hub = hub().await;
    limit(&hub, json!([]), json!([{"repos": ["acme/web"]}])).await;
    let id = format!("{STORED}{SECOND}");
    hub.settings.0.lock().unwrap().get_mut(&id).unwrap().fields["deny"] = json!([{"from_a_later_version": 1}]);
    let why = fatal(run(&node(&hub, comment()), state()).await);
    assert!(why.contains(SECOND) && why.contains("cannot be read"), "{why}");
    assert!(hub.writes().await.is_empty());
    assert_eq!(json!(hub.github.describe_app(SECOND).await.unwrap())["limits"], Value::Null);
    limit(&hub, json!([]), json!([])).await;
    done(run(&node(&hub, comment()), state()).await);
}

/// Changing another entry does not let a workflow in that took the id meanwhile.
#[tokio::test]
async fn saving_again_does_not_allow_a_replaced_workflow() {
    let hub = hub().await;
    let mine = |deny: Value| limits(json!([{"workflows": ["review"]}]), deny);
    let stored = workflows().await;
    hub.github.save_app_limits(SECOND, &mine(json!([])), &stored, None).await.unwrap();
    done(run(&node(&hub, comment()), state()).await);

    let another = WorkflowDefinition { created_at: Utc::now(), ..workflow() };
    stored.put(&another).await.unwrap();
    hub.github.save_app_limits(SECOND, &mine(json!([{"repos": ["a/b"]}])), &stored, None).await.unwrap();
    let why = fatal(run(&node_of(&hub, &another, comment()), state()).await);
    assert!(why.contains("not the one that was allowed"), "{why}");
    // Taken off and added again it is meant.
    for limits in [AppLimits::default(), mine(json!([]))] {
        hub.github.save_app_limits(SECOND, &limits, &stored, None).await.unwrap();
    }
    done(run(&node_of(&hub, &another, comment()), state()).await);
}

// ── writing ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_step_fails_when_its_app_may_not_write_there() {
    let hub = hub().await;
    limit(&hub, json!([]), json!([{"repos": ["acme/*"], "branches": ["staging"]}])).await;
    let labels = json!({"operation": "add_labels", "labels": ["x"], "app": SECOND});
    let merge = json!({"operation": "merge", "app": SECOND});
    let sync = json!({"operation": "sync_branch", "app": SECOND});
    hub.diverged(&[("a", "100644", "1")], &[("a", "100644", "1")], &[("a", "100644", "2")]);
    hub.head("abc123", json!(true));
    for step in [comment(), labels, merge, sync, approval("staging")] {
        let why = refused(&hub, step).await;
        assert!(why.contains("deny list has an entry for repos: acme/*; branches: staging"), "{why}");
    }
    // The main App has no limits.
    let mut main = comment();
    main.as_object_mut().unwrap().remove("app");
    done(run(&node(&hub, main), state()).await);
    assert_eq!(hub.writers().await, ["ghs_inst42"]);
}

#[tokio::test]
async fn only_the_workflows_on_the_allow_list_use_the_app() {
    let hub = hub().await;
    limit(&hub, json!([{"workflows": ["review"], "repos": ["acme/api"]}]), json!([])).await;
    done(run(&node(&hub, comment()), state()).await);
    let copy = WorkflowDefinition { id: "review-copy".into(), ..workflow() };
    let why = fatal(run(&node_of(&hub, &copy, comment()), state()).await);
    assert!(why.contains("its allow list has no entry for workflow 'review-copy', acme/api, branch staging"), "{why}");
}

/// The base branch is GitHub's at that moment, not the workflow's.
#[tokio::test]
async fn a_pull_request_that_got_another_base_branch_is_looked_at_anew() {
    let hub = hub().await;
    limit(&hub, json!([]), json!([{"repos": ["acme/api"], "branches": ["main"]}])).await;
    done(run(&node(&hub, approval("staging")), state()).await);
    assert_eq!(hub.writers().await, ["ghs_inst43"]);

    hub.pulls(&[into("main")]);
    for claimed in ["staging", "main"] {
        refused(&hub, with(approval(claimed), json!({"id": "again"}))).await;
    }
    refused(&hub, comment()).await;
    // It is still `staging` at the look, and `main` when the review is written.
    hub.pulls(&[pull()]);
    let why = refused(&hub, with(approval("main"), json!({"id": "last"}))).await;
    assert!(why.contains("branches: main"), "{why}");
}

/// Commits go to the head branch, which can be a denied one itself.
#[tokio::test]
async fn a_denied_branch_gets_no_commits_as_the_head_of_a_pull_request() {
    let hub = hub().await;
    limit(&hub, json!([]), json!([{"branches": ["main"]}])).await;
    let mut back = pull();
    back["head"]["ref"] = json!("main");
    hub.pulls(&[back]);
    let main = hub.github.client(42).await.unwrap();
    let repo = Repo::parse("acme/api").unwrap();
    let review = WorkflowRef::from(&workflow());
    let writer = |place| {
        let wanted = Use { app: SECOND, workflow: Some(&review), place };
        let (github, main, repo) = (&hub.github, &main, &repo);
        async move { github.writer(Some(wanted), main, repo, &Needs::COMMIT).await.unwrap() }
    };
    assert!(matches!(writer(Place::Head(7)).await, Err(Unusable::Limited(_))));
    assert!(writer(Place::Pull(7)).await.is_ok(), "its merge writes to staging");
    for (base, written, is_allowed) in
        [("main", "carrier/x", false), ("dev", "main", false), ("dev", "carrier/x", true), ("", "carrier/x", false)]
    {
        let used = writer(Place::Branch { base, written }).await;
        assert_eq!(used.is_ok(), is_allowed, "{base} {written}");
    }
    assert!(writer(Place::Default).await.is_err());
}

#[tokio::test]
async fn an_issue_is_about_no_branch() {
    let hub = hub().await;
    hub.api.on(&format!("GET {REPO}/pulls/7"), 404, json!({}));
    limit(&hub, json!([]), json!([{"repos": ["acme/web"], "branches": ["main"]}])).await;
    done(run(&node(&hub, comment()), state()).await);
    limit(&hub, json!([]), json!([{"repos": ["acme/api"], "branches": ["main"]}])).await;
    let why = refused(&hub, comment()).await;
    assert!(why.contains("an unknown branch"), "{why}");
}

#[tokio::test]
async fn approvals_can_always_be_taken_back() {
    let hub = hub().await;
    limit(&hub, json!([]), json!([{"repos": ["acme/*"]}])).await;
    hub.api
        .on("GET /app", 200, json!({"slug": "acme-second"}))
        .on(
            &format!("GET {REPO}/pulls/7/reviews"),
            200,
            json!([{"id": 5, "state": "APPROVED", "commit_id": "abc123", "user": {"login": "acme-second[bot]"}}]),
        )
        .on(&format!("PUT {REPO}/pulls/7/reviews/5/dismissals"), 200, json!({}));
    let taken =
        done(run(&node(&hub, json!({"operation": "dismiss_reviews", "all": true, "app": SECOND})), state()).await);
    assert_eq!(taken["step"]["result"]["dismissed"], json!([5]), "{taken:?}");
    refused(&hub, approval("staging")).await;
}

/// The review was fine when it was written; the approval comes later.
#[tokio::test]
async fn an_approval_held_back_follows_the_limits_of_its_time() {
    let held = json!({"verdict": "comment", "approve_when_ready": "Green now."});
    for (allow, deny) in [
        (json!([]), json!([{"branches": ["staging"]}])),
        (json!([]), json!([{"workflows": ["review"]}])),
        (json!([{"workflows": ["re*"], "branches": ["main"]}]), json!([])),
    ] {
        let hub = hub().await;
        done(run(&node(&hub, with(approval("staging"), held.clone())), state()).await);
        limit(&hub, allow, deny).await;
        let passed = hub.reconciler().run(carrier_core::Object::new()).await;
        assert_eq!(hub.api.bodies(REVIEWS).await.len(), 1, "{passed:?}");
        // It is allowed again before the note is too old.
        limit(&hub, json!([{"workflows": ["review"]}]), json!([])).await;
        hub.reconciler().run(carrier_core::Object::new()).await.unwrap();
        let posted = hub.api.bodies(REVIEWS).await;
        assert_eq!((posted.len(), &posted[1]["event"]), (2, &json!("APPROVE")));
    }
}

const CI: &str = ".github/workflows/ci.yml";

/// The base branch has newer workflow files, which the main App may not push.
fn workflows_ahead(hub: &Hub) {
    let file = |path, content| (path, "100644", content);
    hub.diverged(&[file("a", "1"), file(CI, "1")], &[file("a", "2"), file(CI, "1")], &[file("a", "1"), file(CI, "2")]);
    hub.head("abc123", json!(true));
    hub.merged_files(&[file("a", "2"), file(CI, "2")]);
    hub.api.on(&format!("PUT {REPO}/pulls/7/update-branch"), 403, json!({"message": "Resource not accessible"}));
    hub.api.on(&format!("POST {REPO}/merges"), 201, json!({"sha": "merged"}));
}

#[tokio::test]
async fn a_fallback_app_has_its_limits_too() {
    let hub = hub().await;
    workflows_ahead(&hub);
    let step = json!({"operation": "sync_branch", "fallback_app": SECOND});
    limit(&hub, json!([]), json!([{"branches": ["staging"]}])).await;
    let why = fatal(run(&node(&hub, step.clone()), state()).await);
    assert!(why.contains(SECOND) && why.contains("branches: staging") && why.contains("403"), "{why}");
    assert_eq!(hub.writers().await, ["ghs_inst42"], "only the try of the main App");

    limit(&hub, json!([]), json!([{"branches": ["main"]}])).await;
    run(&node(&hub, step), state()).await.unwrap();
    assert_eq!(hub.writers().await.last().unwrap(), "ghs_inst43");
}

/// `github_fallback_app` of an agent step: the workflow comes with the grant.
#[tokio::test]
async fn an_agents_merge_does_not_get_around_the_limits() {
    let hub = hub().await;
    workflows_ahead(&hub);
    let review = WorkflowRef::from(&workflow());
    let merge = |workflow| {
        let call = json!({"head_sha": "abc123", "base_sha": "tip"});
        resolve_in(&hub, workflow, Some(SECOND), json!({"contents": "write"}), call)
    };
    limit(&hub, json!([{"workflows": ["review"], "branches": ["staging"]}]), json!([])).await;
    let unproven = WorkflowRef { created_at: None, ..review.clone() };
    for workflow in [None, Some(&unproven)] {
        let why = merge(workflow).await.unwrap_err().to_string();
        assert!(why.contains(SECOND) && why.contains("its allow list has no entry"), "{why}");
    }
    limit(&hub, json!([]), json!([{"branches": ["staging"]}])).await;
    assert!(merge(Some(&review)).await.unwrap_err().to_string().contains("branches: staging"));
    assert!(hub.writes().await.is_empty());

    limit(&hub, json!([{"workflows": ["review"], "branches": ["staging"]}]), json!([])).await;
    assert_eq!(merge(Some(&review)).await.unwrap()["app"], SECOND);
}
