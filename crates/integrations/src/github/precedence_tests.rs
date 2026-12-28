use carrier_core::{json, Value};

use crate::github::fixture::{pull, with, Hub};
use crate::github::policy::GitHubPolicy;

const REVIEW: &str = "github-review-pull-requests";
const AUTOBUMP: &str = "setup:github:autobump";

/// The shipped rules of these setups for acme/api.
fn shipped(setups: &[&str]) -> Vec<Value> {
    let all: Value = serde_norway::from_str(include_str!("../../packs/github/setups.yaml")).unwrap();
    let find = |key: &&str| all.as_array().unwrap().iter().find(|setup| setup["key"] == **key).unwrap();
    let rules = setups.iter().flat_map(|key| find(key)["rules"].as_array().unwrap().clone());
    rules.map(|rule| with(rule, json!({"repos": ["acme/api"]}))).collect()
}

fn opened(changes: Value) -> Value {
    json!({
        "action": "opened", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "pull_request": with(pull(), changes),
    })
}

/// What an opened pull request starts under these rules.
async fn started(rules: Vec<Value>, changes: Value) -> Vec<String> {
    let hub = Hub::start().await;
    hub.policy(json!({"rules": rules})).await;
    hub.pulls(&[with(pull(), changes.clone())]);
    hub.deliver("pull_request", "opened", &opened(changes)).await;
    hub.started()
}

#[tokio::test]
async fn updates_are_reviewed_only_where_nothing_else_validates_them() {
    let ada = || json!({"user": {"login": "ada"}});
    let updates = || shipped(&["autofix", "autobump"]);
    let (mut review_first, mut review_last) = (shipped(&["review"]), updates());
    review_first.extend(updates());
    review_last.extend(shipped(&["review"]));
    assert_eq!(started(shipped(&["review"]), json!({})).await, [REVIEW]);
    for both in [review_first, review_last] {
        assert!(started(both.clone(), json!({})).await.is_empty());
        // Also when that workflow is at work on it, or done.
        for label in ["carrier-fixing", "carrier-approved", "carrier-needs-human"] {
            assert!(started(both.clone(), json!({"labels": [{"name": label}]})).await.is_empty(), "{label}");
        }
        assert_eq!(started(both.clone(), ada()).await, [REVIEW]);

        // Its rule changed.
        for (change, expected) in [
            (json!({"name": "our updates"}), &[][..]),
            (json!({"enabled": false}), &[REVIEW]),
            (json!({"repos": ["acme/web"]}), &[REVIEW]),
        ] {
            let mut rules = both.clone();
            let updates = rules.iter_mut().find(|rule| rule["origin"] == AUTOBUMP).unwrap();
            *updates = with(updates.clone(), change.clone());
            assert_eq!(started(rules, json!({})).await, expected, "{change}");
        }
        let without = both.into_iter().filter(|rule| rule["origin"] != AUTOBUMP).collect();
        assert_eq!(started(without, json!({})).await, [REVIEW]);
    }
}

/// A review that failed before the other setup was selected.
#[tokio::test]
async fn a_failed_run_is_not_repeated_for_what_another_rule_is_about_now() {
    for (setups, repeated) in [(&["review"][..], 1), (&["review", "autofix", "autobump"], 0)] {
        let hub = Hub::start().await;
        hub.policy(json!({"rules": shipped(&["review"])})).await;
        hub.deliver("pull_request", "opened", &opened(json!({}))).await;
        hub.starter.runs.0.lock().unwrap()[0].status = carrier_core::model::RunStatus::Failed;
        hub.policy(json!({"rules": shipped(setups)})).await;
        let params = json!({"min_age_minutes": 0}).as_object().cloned().unwrap();
        let done = carrier_core::ports::MaintenanceJob::run(&hub.reconciler(), params).await.unwrap();
        assert_eq!(done["started"], repeated, "{setups:?}");
    }
}

#[tokio::test]
async fn a_rule_about_some_pull_requests_covers_only_those() {
    let rules = |changes: Value| {
        let theirs = json!({"name": "theirs", "events": ["check_run"], "pull_request": true, "action": "workflow",
                            "workflow_id": "w"});
        let ours = json!({"name": "ours", "events": ["pull_request"], "action": "workflow", "workflow_id": "ours",
                          "yields_to": ["theirs"]});
        vec![with(theirs, changes), ours]
    };
    assert!(started(rules(json!({"update_types": ["minor"]})), json!({})).await.is_empty());
    for other in [
        json!({"update_types": ["major"]}),
        json!({"labels": ["urgent"]}),
        json!({"branches": ["main"]}),
        json!({"pull_request": false}),
    ] {
        assert_eq!(started(rules(other.clone()), json!({})).await, ["ours"], "{other}");
    }
}

#[test]
fn rules_that_wait_for_each_other_are_refused() {
    let rule = |name: &str, to: &str| {
        json!({"name": name, "origin": format!("o:{name}"), "events": ["push"], "action": "workflow",
               "workflow_id": "w", "yields_to": [to]})
    };
    for rules in [json!([rule("a", "a")]), json!([rule("a", "b"), rule("b", "a")]), json!([rule("a", "o:a")])] {
        let error = GitHubPolicy::parse(json!({"rules": rules})).unwrap_err().to_string();
        assert!(error.contains("yields to others itself"), "{error}");
    }
    assert!(GitHubPolicy::parse(json!({"rules": [rule("a", "nobody yet")]})).is_ok());
}
