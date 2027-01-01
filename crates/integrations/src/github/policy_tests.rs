use carrier_core::json;

use super::*;
use crate::github::fixture::{check, pull, running, with};

fn rule(changes: Value) -> Result<Rule> {
    let base = json!({"name": "r", "action": "workflow", "workflow_id": "wf"});
    let policy = GitHubPolicy::parse(json!({"rules": [with(base, changes)]}))?;
    Ok(policy.rules[0].clone())
}

fn on(changes: Value, event: &GitHubEvent) -> bool {
    rule(changes).unwrap().matches(event)
}

/// A finished check of a Dependabot pull request.
fn event() -> GitHubEvent {
    let mut event = GitHubEvent::new(EventKind::CheckRun, "acme/api");
    event.action = "completed".into();
    event.conclusion = "success".into();
    event.set_pull_request(&pull());
    event.update_type = Some(UpdateType::Patch);
    event
}

#[test]
fn filters() {
    let merge = json!({
        "action": "auto_merge", "events": ["check_run"], "conclusions": ["success"], "branches": ["staging"],
        "authors": ["dependabot[bot]"], "update_types": ["patch", "minor"],
    });
    assert!(on(merge.clone(), &event()));
    assert!(!on(merge.clone(), &GitHubEvent { conclusion: "failure".into(), ..event() }));
    assert!(!on(merge.clone(), &GitHubEvent { base_branch: "main".into(), ..event() }));
    assert!(!on(merge.clone(), &GitHubEvent { pr_author: "mallory".into(), ..event() }));
    assert!(!on(merge.clone(), &GitHubEvent { update_type: Some(UpdateType::Major), ..event() }));
    assert!(!on(with(merge, json!({"enabled": false})), &event()));
    for (filter, matches) in [
        (json!({"repos": ["acme/*"]}), true),
        (json!({"repos": ["other/*"]}), false),
        (json!({"labels": ["DEPENDENCIES", "x"]}), true),
        (json!({"labels": ["x"]}), false),
        (json!({"exclude_labels": ["Dependencies"]}), false),
        (json!({"exclude_labels": ["needs_human"]}), true),
        (json!({"pull_request": false}), false),
        (json!({"events": ["push"]}), false),
    ] {
        assert_eq!(on(filter.clone(), &event()), matches, "{filter}");
    }
    // Without a pull request the event's own branch counts.
    let branch = GitHubEvent { branch: "staging".into(), ..GitHubEvent::new(EventKind::CheckRun, "acme/api") };
    assert!(on(json!({"pull_request": false, "branches": ["staging"]}), &branch));
    assert!(!on(json!({"pull_request": true}), &branch));
}

/// An update somebody else added commits to, whatever its size.
#[test]
fn edited_updates_are_taken_where_a_rule_asks_for_them() {
    let major = json!({"update_types": ["major"]});
    let edited = with(major.clone(), json!({"include_edited": true}));
    for (is_edited, takes) in [(Some(true), true), (Some(false), false), (None, false)] {
        let event = GitHubEvent { pr_edited: is_edited, ..event() };
        assert_eq!(on(edited.clone(), &event), takes, "{is_edited:?}");
        assert!(!on(major.clone(), &event));
        assert!(on(edited.clone(), &GitHubEvent { update_type: Some(UpdateType::Major), ..event.clone() }));
        assert!(!on(with(edited.clone(), json!({"labels": ["x"]})), &event));
    }
    // Without the option an edited update is as big as its head commit says, and never smaller.
    let grouped = GitHubEvent { head_update_type: Some(UpdateType::Major), pr_edited: Some(true), ..event() };
    let small = json!({"update_types": ["patch", "minor"]});
    assert!(on(major.clone(), &grouped) && on(edited, &grouped) && !on(small.clone(), &grouped));
    let hidden =
        GitHubEvent { update_type: Some(UpdateType::Major), head_update_type: Some(UpdateType::Patch), ..grouped };
    assert!(on(major.clone(), &hidden) && !on(small, &hidden));
    let stored = json!(rule(major).unwrap());
    assert!(stored.get("include_edited").is_none(), "older versions can read a policy without it: {stored}");
}

#[test]
fn issue_filters() {
    let mut comment = GitHubEvent::new(EventKind::IssueComment, "acme/api");
    comment.issue_author = "alice".into();
    comment.comment_author = "bob".into();
    assert!(on(json!({"events": ["issue_comment"], "authors": ["bob"]}), &comment));
    assert!(!on(json!({"events": ["issue_comment"], "authors": ["alice"]}), &comment));
    comment.issue_is_pr = true;
    assert!(!on(json!({"events": ["issue_comment"]}), &comment));
    assert!(on(json!({"events": ["issue_comment"], "on_pull_requests": true}), &comment));
}

#[test]
fn could_match_ignores_only_what_a_listed_pull_request_cannot_answer() {
    let wanted = json!({"repos": ["acme/api"], "update_types": ["major"], "labels": ["dependencies"]});
    let listed = GitHubEvent { update_type: None, conclusion: String::new(), ..event() };
    let could = |changes: Value| rule(with(wanted.clone(), changes)).unwrap().could_match(&listed);
    assert!(could(json!({"conclusions": ["failure"]})));
    assert!(!could(json!({"repos": ["acme/other"]})));
    assert!(!could(json!({"labels": ["x"]})));
    assert!(!could(json!({"branches": ["main"]})));
}

#[test]
fn unsafe_or_incomplete_rules_are_refused() {
    let head = json!("pr_head");
    for (changes, message) in [
        (json!({"workflow_id": ""}), "workflow_id"),
        (json!({"name": " "}), "needs a name"),
        (json!({"events": ["release"]}), "unknown event"),
        (json!({"update_types": ["huge"]}), "unknown update type"),
        (json!({"pull_request": true, "wait_for_all_checks": true}), "wait_for_all_checks requires dedupe: pr_head"),
        (json!({"action": "auto_merge", "pull_request": true, "dedupe": head}), "only to action: workflow"),
        (json!({"events": ["push"], "dedupe": head}), "targets pull requests"),
        (json!({"dedupe": head}), "targets pull requests"),
        (json!({"include_edited": true}), "without those the rule takes every size"),
        (
            json!({"action": "auto_merge", "update_types": ["minor"], "include_edited": true}),
            "only to action: workflow",
        ),
        (json!({"restart_on_conflict": true}), "restart_on_conflict requires dedupe: pr_head"),
        (json!({"exclude_labels": ["done"], "restart_ignores_labels": ["done"]}), "only with restart_on_conflict"),
        (
            json!({"pull_request": true, "dedupe": head, "restart_on_conflict": true, "restart_ignores_labels": ["x"]}),
            "'x' is not in exclude_labels",
        ),
    ] {
        let error = rule(changes.clone()).unwrap_err().to_string();
        assert!(error.contains(message), "{changes}: {error}");
    }
    assert!(rule(json!({"events": ["check_run"], "dedupe": head})).is_ok());
    assert!(rule(json!({"events": ["push"], "pull_request": true, "dedupe": head})).is_ok());
    for (merge, message) in [
        (json!({"base_branches": ["staging", "main"]}), "never allowed"),
        (json!({"base_branches": ["staging"], "update_types": ["major"]}), "only"),
        (json!({"base_branches": ["*"]}), "exact names"),
    ] {
        let error = GitHubPolicy::parse(json!({"auto_merge": merge})).unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
    }
    let twice = json!({"name": "a", "action": "auto_merge"});
    assert!(GitHubPolicy::parse(json!({"rules": [twice, twice]})).unwrap_err().to_string().contains("unique"));
}

#[test]
fn details_are_fetched_only_when_a_rule_needs_them() {
    let needs = |changes| {
        let base = json!({"name": "r", "action": "workflow", "workflow_id": "wf"});
        GitHubPolicy::parse(json!({"rules": [with(base, changes)]})).unwrap().needs_pull_request()
    };
    assert!(!needs(json!({})) && !needs(json!({"enabled": false, "authors": ["x"]})));
    assert!(needs(json!({"exclude_labels": ["x"]})) && needs(json!({"action": "auto_merge"})));
}

#[test]
fn merge_guards() {
    let policy = AutoMergePolicy { base_branches: vec!["staging".into()], ..Default::default() };
    assert_eq!(policy.pull_refusal(&pull()), None);
    for (changes, reason) in [
        (json!({"base": {"ref": "develop"}}), "not in the auto-merge allowlist"),
        (json!({"user": {"login": "octocat"}}), "author 'octocat'"),
        (json!({"draft": true}), "draft"),
        (json!({"state": "closed"}), "not open"),
        (json!({"mergeable": false}), "not mergeable"),
    ] {
        let refusal = policy.pull_refusal(&with(pull(), changes)).unwrap();
        assert!(refusal.contains(reason), "{refusal}");
    }
    // The default branch, whatever it is called, also when nobody says so.
    for (default, reason) in
        [("staging", "merging into 'staging' is never allowed"), ("", "which branch is the default")]
    {
        let base = json!({"ref": "staging", "repo": {"full_name": "acme/api", "default_branch": default}});
        let refusal = policy.pull_refusal(&with(pull(), json!({"base": base}))).unwrap();
        assert!(refusal.contains(reason), "{refusal}");
    }
    // Even with a policy that never went through validation.
    let tampered = AutoMergePolicy { base_branches: vec!["main".into(), "master".into()], ..Default::default() };
    for base in ["main", "Master"] {
        assert!(tampered
            .pull_refusal(&with(pull(), json!({"base": {"ref": base}})))
            .unwrap()
            .contains("never allowed"));
    }
    assert!(policy.update_refusal(UpdateType::Minor).is_none());
    assert!(policy.update_refusal(UpdateType::Major).unwrap().contains("major update"));
}

#[test]
fn check_states() {
    let green = check("build", "success");
    let red = check("lint", "timed_out");
    let none = json!({"state": "pending", "total_count": 0});
    let status = |state: &str| json!({"state": state, "total_count": 1});
    for (runs, status, wanted, text) in [
        (vec![green.clone()], none.clone(), "green", ""),
        (vec![green.clone()], status("success"), "green", ""),
        (vec![], none.clone(), "pending", "no checks"),
        (vec![running("build")], none.clone(), "pending", "still in_progress"),
        // Red decides at once, whatever still runs.
        (vec![running("build"), red], none, "red", "timed_out"),
        (vec![green.clone()], status("failure"), "red", "commit status is failure"),
        (vec![green], status("pending"), "pending", "commit status is pending"),
    ] {
        let (state, why) = match Checks::of(&runs, &status) {
            Checks::Green => ("green", String::new()),
            Checks::Pending(why) => ("pending", why),
            Checks::Red(why) => ("red", why),
        };
        assert_eq!(state, wanted, "{runs:?} {status}");
        assert!(why.contains(text), "{why}");
    }
}

#[test]
fn a_fork_or_an_unknown_origin_does_not_pass_skip_forks() {
    let skips = json!({"skip_forks": true});
    assert!(on(skips.clone(), &event()));
    for from_fork in [Some(true), None] {
        assert!(!on(skips.clone(), &GitHubEvent { pr_from_fork: from_fork, ..event() }));
        assert!(on(json!({}), &GitHubEvent { pr_from_fork: from_fork, ..event() }));
    }
    assert!(!on(json!({"skip_drafts": true}), &GitHubEvent { pr_draft: true, ..event() }));
    assert!(rule(json!({"on_conflict": true})).is_err());
    // Policies that do not use them are stored as before.
    let stored = json!(rule(json!({})).unwrap());
    assert!(["skip_forks", "skip_drafts", "on_conflict"].iter().all(|key| stored.get(key).is_none()));
}

#[test]
fn only_named_repositories_are_an_exception_for_internal_sources() {
    let parse = |repos: Value| GitHubPolicy::parse(json!({"research_in_public_repos": repos}));
    assert_eq!(parse(json!([" acme/api ", ""])).unwrap().research_in_public_repos, ["acme/api"]);
    assert!(json!(GitHubPolicy::default()).get("research_in_public_repos").is_none());
    // "Everywhere" is no answer to give by accident.
    assert!(parse(json!(["*"])).is_err());
}

#[test]
fn repositories_to_look_things_up_in_are_named_one_by_one() {
    let parse = |repos: Value| GitHubPolicy::parse(json!({"research_repositories": repos}));
    assert_eq!(parse(json!([" acme/terraform ", ""])).unwrap().research_repositories, ["acme/terraform"]);
    assert!(json!(GitHubPolicy::default()).get("research_repositories").is_none());
    for bad in ["acme/*", "terraform", "acme/", "acme/a/b", "{x}/y"] {
        assert!(parse(json!([bad])).is_err(), "{bad}");
    }
}
