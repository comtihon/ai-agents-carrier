use std::sync::Arc;

use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};

use super::*;
use crate::github::fixture::{check, pull, running, with, Hub, REPO};
use crate::github::GitHubStep;
use crate::testing::{build, context, done};

fn node(hub: &Hub, changes: Value) -> Arc<dyn Node> {
    let step = with(json!({"id": "ready", "type": "github", "operation": "check_mergeable"}), changes);
    build(&GitHubStep::new(hub.github.clone(), hub.effects.clone()), step, json!([])).unwrap()
}

async fn ask(node: &Arc<dyn Node>, scratch: Option<Value>) -> Result<NodeOutcome, NodeError> {
    let payload = json!({"repo": "acme/api", "pr_number": 7, "installation_id": "42"});
    let state = json!({"trigger_payload": payload, "qa": {"sha": "abc123"}});
    node.run(NodeContext { scratch, ..context(state) }).await
}

async fn answer(hub: &Hub, changes: Value) -> Value {
    done(ask(&node(hub, changes), None).await)["ready"]["result"].clone()
}

/// The base branch with these checks.
fn base(hub: &Hub, runs: Value) {
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "tip"}}));
    hub.checks("tip", runs);
}

#[tokio::test]
async fn only_the_expected_head_is_mergeable() {
    let hub = Hub::start().await;
    let green = json!({"state": "green", "failing": [], "pending": [], "only_base_failures": false});
    let ready = answer(&hub, json!({"expected_head_sha": "{qa.sha}"})).await;
    assert_eq!((&ready["mergeable"], &ready["head_sha"], &ready["checks"]), (&json!(true), &json!("abc123"), &green));
    assert_eq!(answer(&hub, json!({})).await["mergeable"], true);
    for (expected, why) in [("old", "not old"), ("abc", "not abc"), ("{qa.nothing}", "is empty")] {
        let answer = answer(&hub, json!({"expected_head_sha": expected})).await;
        assert_eq!(answer["mergeable"], false, "{expected}");
        assert!(answer["reason"].as_str().unwrap().contains(why), "{answer}");
    }
}

#[tokio::test]
async fn unknown_is_never_mergeable() {
    let hub = Hub::start().await;
    hub.head("abc123", json!(null));
    let step = node(&hub, json!({}));
    let Ok(NodeOutcome::Again { scratch, .. }) = ask(&step, None).await else { panic!("not waiting") };
    hub.head("abc123", json!(false));
    let conflict = done(ask(&step, Some(scratch)).await)["ready"]["result"].clone();
    assert_eq!(conflict["mergeable"], false);
    assert!(conflict["reason"].as_str().unwrap().contains("conflicts"));
    hub.head("abc123", json!(null));
    let late = answer(&hub, json!({"wait_seconds": 0})).await;
    assert_eq!((&late["mergeable"], &late["state"]), (&json!(false), &json!("unknown")));
    hub.pulls(&[with(pull(), json!({"state": "closed"}))]);
    assert!(matches!(ask(&step, None).await, Err(NodeError::CancelRun(_))));
}

#[tokio::test]
async fn a_cancelled_check_counts_until_a_newer_one_replaces_it() {
    let hub = Hub::start().await;
    let run = |id: u64, conclusion| with(check("test", conclusion), json!({"id": id}));
    for (runs, state) in [
        (json!([run(1, "cancelled"), run(2, "success")]), "green"),
        (json!([run(2, "success"), run(1, "cancelled")]), "green"),
        (json!([run(1, "cancelled"), with(running("test"), json!({"id": 2}))]), "pending"),
        (json!([run(1, "success"), run(2, "cancelled")]), "red"),
        (json!([run(1, "failure"), run(2, "success")]), "red"),
        (json!([run(1, "cancelled"), with(check("lint", "success"), json!({"id": 2}))]), "red"),
    ] {
        hub.checks("abc123", runs.clone());
        base(&hub, json!([]));
        assert_eq!(answer(&hub, json!({})).await["checks"]["state"], state, "{runs}");
    }
}

#[tokio::test]
async fn waits_for_checks_when_told_to() {
    let hub = Hub::start().await;
    hub.checks("abc123", json!([running("test")]));
    let checks = answer(&hub, json!({})).await["checks"].clone();
    assert_eq!((&checks["state"], &checks["pending"]), (&json!("pending"), &json!(["test"])));
    let step = node(&hub, json!({"wait_for_checks": true}));
    assert!(matches!(ask(&step, None).await, Ok(NodeOutcome::Again { .. })));
    // Carrier's own check would wait for itself.
    let own = with(running("carrier"), json!({"app": {"slug": "carrier-test"}}));
    hub.checks("abc123", json!([own, check("test", "success")]));
    assert_eq!(done(ask(&step, None).await)["ready"]["result"]["checks"]["state"], "green");
    hub.checks("abc123", json!([]));
    assert_eq!(answer(&hub, json!({"wait_for_checks": true, "wait_seconds": 0})).await["checks"]["state"], "none");
}

#[tokio::test]
async fn failures_of_the_base_branch_are_told_apart() {
    let hub = Hub::start().await;
    let failing = [check("deploy", "failure"), check("lint", "failure"), check("new", "timed_out"), running("slow")];
    hub.checks("abc123", json!(failing));
    hub.status(
        "abc123",
        json!({"total_count": 1, "statuses": [{"context": "ci", "state": "failure", "target_url": "u"}]}),
    );
    base(&hub, json!([check("deploy", "failure"), check("lint", "success"), check("ci", "failure")]));
    let checks = answer(&hub, json!({})).await["checks"].clone();
    let failing: Vec<_> =
        checks["failing"].as_array().unwrap().iter().map(|c| (&c["name"], &c["fails_on_base"])).collect();
    // The check run `ci` there is not the commit status `ci` here.
    let (yes, no, unknown) = (json!(true), json!(false), json!(null));
    let names = ["deploy", "lint", "new", "ci"].map(|name| json!(name));
    assert_eq!(failing, [(&names[0], &yes), (&names[1], &no), (&names[2], &unknown), (&names[3], &unknown)]);
    assert_eq!((&checks["state"], &checks["only_base_failures"]), (&json!("red"), &json!(false)));

    hub.checks("abc123", json!([check("deploy", "failure")]));
    assert_eq!(answer(&hub, json!({})).await["checks"]["only_base_failures"], true);
    base(&hub, json!([running("deploy")]));
    assert_eq!(answer(&hub, json!({})).await["checks"]["only_base_failures"], false);
}

#[tokio::test]
async fn workflow_files_that_both_sides_changed_are_reported() {
    const CI: &str = ".github/workflows/ci.yml";
    let files = |ci, code| [(CI, "100644", ci), ("a.py", "100644", code)];
    for (head, tip, outdated) in [
        (files("2", "1"), files("3", "1"), true),
        (files("2", "1"), files("1", "3"), false),
        (files("1", "2"), files("3", "1"), false),
    ] {
        let hub = Hub::start().await;
        hub.diverged(&files("1", "1"), &head, &tip);
        hub.head("abc123", json!(true));
        assert_eq!(answer(&hub, json!({})).await["workflows_outdated"], outdated, "{head:?} {tip:?}");
        hub.compared("tip", "abc123", 0);
        assert_eq!(answer(&hub, json!({})).await["workflows_outdated"], false);
        // Not a reason to fail.
        hub.api.on(&format!("GET {REPO}/compare/tip...abc123"), 500, json!({}));
        assert_eq!(answer(&hub, json!({})).await["workflows_outdated"], json!(null));
    }
}

/// The shipped review asks a researcher only if this is `true`.
#[tokio::test]
async fn internal_sources_are_only_for_people_in_private_repositories() {
    let hub = Hub::start().await;
    let shipped: Value = serde_norway::from_str(include_str!("../../packs/github/review-pull-requests.yaml")).unwrap();
    let steps = shipped["steps"].as_array().unwrap();
    let pool = &steps.iter().find(|step| step["id"] == "review").unwrap()["agent_pool"];
    let researcher = pool.as_array().unwrap().iter().find(|entry| entry["role"] == "researcher").unwrap();
    let when = carrier_expr::Condition::parse(researcher["when"].as_str().unwrap()).unwrap();

    let repo = |visibility: Value| with(json!({"full_name": "acme/api"}), visibility);
    let by = |user: Value, base: Value, head: &str| {
        with(
            pull(),
            json!({
                "user": user, "base": {"ref": "staging", "repo": base},
                "head": {"ref": "feature", "sha": "abc123", "repo": {"full_name": head}},
            }),
        )
    };
    let ada = json!({"login": "ada", "type": "User"});
    let private = repo(json!({"private": true}));
    let public = repo(json!({"private": false}));
    let bots = [
        json!({"login": "dependabot[bot]", "type": "Bot"}),
        json!({"login": "renovate[bot]", "type": "User"}),
        json!({"login": "ada"}),
        json!({"login": "", "type": "User"}),
        json!(null),
    ];
    // Without the setting, then with it for this repository.
    let mut cases = vec![
        (by(ada.clone(), private.clone(), "acme/api"), [true, true]),
        (by(ada.clone(), public.clone(), "acme/api"), [false, true]),
        // GitHub does not say.
        (by(ada.clone(), repo(json!({})), "acme/api"), [false, true]),
        (by(ada.clone(), repo(json!({"private": "true"})), "acme/api"), [false, true]),
        (by(ada.clone(), private.clone(), "eve/api"), [false, false]),
        (by(ada.clone(), private.clone(), ""), [false, false]),
    ];
    for bot in bots {
        cases.push((by(bot.clone(), private.clone(), "acme/api"), [false, false]));
        cases.push((by(bot, public.clone(), "acme/api"), [false, false]));
    }
    for (at, policy) in [json!({}), json!({"research_in_public_repos": ["ACME/*"]})].into_iter().enumerate() {
        hub.policy(policy).await;
        for (pull, expected) in &cases {
            hub.pulls(std::slice::from_ref(pull));
            let answer = answer(&hub, json!({})).await;
            assert_eq!(answer["internal_sources"], expected[at], "{pull}");
            let state = json!({"look": {"result": answer}});
            let asked = when.try_eval(state.as_object().unwrap(), carrier_expr::Missing::Fallback).unwrap();
            assert_eq!(asked, expected[at]);
        }
    }
}

/// Updates of bots, too: the shipped repair asks its researcher only if the
/// first step lists repositories.
#[tokio::test]
async fn how_things_run_is_looked_up_for_members_only() {
    let hub = Hub::start().await;
    let shipped: Value = serde_norway::from_str(include_str!("../../packs/github/fix-pull-requests.yaml")).unwrap();
    let steps = shipped["steps"].as_array().unwrap();
    let first = steps.iter().find(|step| step["operation"] == "check_pr_open").unwrap();
    let places: Vec<&Value> = steps
        .iter()
        .filter_map(|step| step["agent_pool"].as_array())
        .flatten()
        .filter(|entry| entry["role"] == "repository-researcher")
        .collect();
    assert_eq!(places.len(), 2);
    hub.policy(json!({"research_repositories": ["Acme/terraform", "other/terraform"]})).await;
    let by_bot = |base: Value, head: &str| {
        with(
            pull(),
            json!({
                "user": {"login": "dependabot[bot]", "type": "Bot"}, "base": {"ref": "staging", "repo": base},
                "head": {"ref": "bump", "sha": "abc123", "repo": {"full_name": head}},
            }),
        )
    };
    let private = json!({"full_name": "acme/api", "private": true});
    for (pull, expected) in [
        (by_bot(private.clone(), "acme/api"), json!(["Acme/terraform"])),
        (by_bot(private.clone(), "eve/api"), json!([])),
        (by_bot(private, ""), json!([])),
        (by_bot(json!({"full_name": "acme/api", "private": false}), "acme/api"), json!([])),
        (by_bot(json!({"full_name": "acme/api"}), "acme/api"), json!([])),
    ] {
        hub.pulls(std::slice::from_ref(&pull));
        let step = json!({"operation": "check_pr_open", "output_key": first["output_key"]});
        let state = done(ask(&node(&hub, step), None).await);
        assert_eq!(state["opened"]["result"]["research_repositories"], expected, "{pull}");
        for place in &places {
            let when = carrier_expr::Condition::parse(place["when"].as_str().unwrap()).unwrap();
            let asked = when.try_eval(&state, carrier_expr::Missing::Fallback).unwrap();
            assert_eq!(asked, expected != json!([]));
            if asked {
                let names = carrier_expr::render_value(&place["github_repositories"][0], &state);
                assert_eq!(names, expected);
            }
        }
    }
}
