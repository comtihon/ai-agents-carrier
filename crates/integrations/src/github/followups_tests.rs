use carrier_core::json;

use crate::github::policy::GitHubPolicy;

/// A workflow that pushes would answer its own commits.
#[test]
fn only_a_rule_that_asks_for_it_catches_up() {
    let rule = |more: carrier_core::Value| {
        let base = json!({"name": "r", "events": ["check_run"], "pull_request": true, "action": "workflow",
                          "workflow_id": "w", "catch_up": true});
        GitHubPolicy::parse(json!({"rules": [crate::github::fixture::with(base, more)]}))
    };
    assert!(rule(json!({"dedupe": "pr_head"})).is_ok());
    for bad in [json!({}), json!({"dedupe": "pr_head", "wait_for_all_checks": true})] {
        assert!(rule(bad.clone()).unwrap_err().to_string().contains("catch_up"), "{bad}");
    }
}
