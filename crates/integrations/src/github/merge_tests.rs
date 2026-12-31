//! What a pull request updates, whoever pushed to it since.

use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Object};

use super::*;
use crate::github::fixture::{check, commit_by, pull, with, Hub, REPO};
use crate::github::router::Outcome;

const APP: &str = "carrier-test[bot]";

/// Dependabot's own commit; the title of [`group`] does not say its size.
fn update(size: &str) -> Value {
    let message = format!(
        "Bump the all group\n\nUpdates `httpx` from 1.2.0 to 1.3.0\n\n- dependency-name: httpx\n  \
         update-type: version-update:semver-{size}\n"
    );
    commit_by("own", DEPENDABOT, &["0"], &message)
}

/// What somebody else put on top.
fn on_top(login: &str, message: &str) -> Value {
    commit_by("top", login, &["own"], message)
}

fn group() -> Value {
    with(pull(), json!({"title": "Bump the all group with 2 updates"}))
}

/// One whose title says it, whoever pushed to it.
fn single() -> Value {
    with(pull(), json!({"title": "Bump httpx from 1.2.0 to 1.3.0"}))
}

/// Dependabot's pull requests as an installation shares them out that merges
/// plain small updates with a workflow of the repository.
fn rules(major: Value) -> Value {
    let rule = |name: &str, more: Value| {
        let base = json!({"name": name, "events": ["check_run"], "pull_request": true, "authors": [DEPENDABOT],
            "exclude_labels": ["carrier-fixing", "carrier-needs-human", "carrier-approved"], "action": "workflow",
            "workflow_id": "fix", "dedupe": "pr_head", "wait_for_all_checks": true});
        with(base, more)
    };
    let red = rule("red", json!({"conclusions": ["failure", "timed_out"]}));
    json!({"rules": [rule("major", with(json!({"update_types": ["major"]}), major)), red]})
}

async fn seen(hub: &Hub) -> GitHubEvent {
    let mut event = GitHubEvent::new(crate::github::events::EventKind::CheckRun, "acme/api");
    event.pr_number = Some(7);
    let client = hub.github.client(42).await.unwrap();
    let policy = hub.github.policy().await.unwrap();
    enrich(&client, &Repo::parse("acme/api").unwrap(), &mut event, &policy).await;
    event
}

#[tokio::test]
async fn a_push_does_not_change_the_size_of_an_update() {
    use UpdateType::{Major, Minor, Patch};
    let hub = Hub::start().await;
    let merge = on_top("github-actions[bot]", "Merge branch 'staging'");
    // Anybody can write such a line into a commit.
    let forged = on_top("ada", "update-type: version-update:semver-patch");
    for (commits, size, edited) in [
        (vec![update("minor")], Minor, false),
        (vec![update("patch"), merge.clone()], Patch, true),
        (vec![update("minor"), on_top(APP, "Fix the tests")], Minor, true),
        (vec![update("major"), forged.clone()], Major, true),
    ] {
        hub.commits(group(), &commits);
        let before = hub.api.calls("GET").await.len();
        let event = seen(&hub).await;
        assert_eq!((event.update_type, event.update_type_source), (Some(size), Some(UpdateSource::Metadata)));
        assert_eq!(event.pr_edited, Some(edited), "{commits:?}");
        // As many requests as when only the head was read.
        assert_eq!(hub.api.calls("GET").await.len() - before, 2);
    }
    // There are more commits than GitHub lists at once.
    hub.commits(group(), &[update("minor")]);
    let mut pr = with(group(), json!({"commits": 101}));
    pr["head"]["sha"] = json!("top");
    hub.api.on(&format!("GET {REPO}/pulls/7"), 200, pr);
    let event = seen(&hub).await;
    assert_eq!((event.update_type, event.pr_edited), (Some(Minor), Some(true)));
}

#[tokio::test]
async fn without_a_commit_github_vouches_for_the_head_counts() {
    let hub = Hub::start().await;
    let mut unsigned = update("minor");
    unsigned["commit"]["verification"]["verified"] = json!(false);
    hub.commits(group(), &[unsigned]);
    let event = seen(&hub).await;
    assert_eq!((event.update_type, event.pr_edited), (Some(UpdateType::Minor), Some(true)));

    // GitHub does not list them, and the pull request of somebody else is not asked for them.
    let hub = Hub::start().await;
    let theirs = with(group(), json!({"user": {"login": "renovate[bot]"}}));
    for pr in [group(), theirs] {
        hub.pulls(&[pr]);
        hub.commit("abc123", "update-type: version-update:semver-patch");
        let event = seen(&hub).await;
        assert_eq!((event.update_type, event.pr_edited), (Some(UpdateType::Patch), None));
    }
    assert_eq!(hub.api.calls(&format!("GET {REPO}/pulls/7/commits")).await.len(), 1);
}

/// It was cut off after a push, or its approval was taken back: the
/// repository's workflow does not merge it, and it is no major update.
#[tokio::test]
async fn an_edited_update_that_nobody_approved_is_picked_up_without_an_event() {
    let edited = [update("minor"), on_top(APP, "Fix the tests")];
    for (option, commits, started) in [
        (json!({}), &edited[..], 0),
        (json!({"include_edited": true}), &edited[..], 1),
        (json!({"include_edited": true}), &edited[..1], 0),
    ] {
        let hub = Hub::start().await;
        hub.policy(rules(option.clone())).await;
        hub.commits(single(), commits);
        for sha in ["own", "top"] {
            hub.checks(sha, json!([check("test", "success")]));
        }
        assert_eq!(hub.sweeper().run(Object::new()).await.unwrap()["started"], started, "{option}");
        assert_eq!(hub.sweeper().run(Object::new()).await.unwrap()["started"], 0, "once for each head");
        for label in ["carrier-approved", "carrier-needs-human"] {
            let hub = Hub::start().await;
            hub.policy(rules(option.clone())).await;
            hub.commits(with(single(), json!({"labels": [{"name": label}]})), commits);
            hub.checks("top", json!([check("test", "success")]));
            assert_eq!(hub.sweeper().run(Object::new()).await.unwrap()["started"], 0, "{label}");
        }
    }
}

fn checked(sha: &str) -> Value {
    json!({"action": "completed", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
        "check_run": {"name": "t", "head_sha": sha, "status": "completed", "conclusion": "success",
                      "pull_requests": [{"number": 7, "base": {"ref": "staging"}, "head": {"ref": "b"}}]}})
}

/// The rules of docs/github.md and docs/github-setup.md: what the first one
/// would not merge is left to the second, with and without the option.
#[tokio::test]
async fn what_auto_merge_refuses_falls_through_to_the_rule_for_majors() {
    let merge = json!({"name": "merge", "events": ["check_run"], "conclusions": ["success"], "action": "auto_merge",
        "authors": [DEPENDABOT], "update_types": ["patch", "minor"]});
    let major = json!({"name": "major", "events": ["check_run"], "conclusions": ["success"], "action": "workflow",
        "authors": [DEPENDABOT], "update_types": ["major"], "workflow_id": "review"});
    let merged = |sha: &str| Outcome::Merge { rule: "merge".into(), merged: Ok(sha.into()) };
    let started = || Outcome::Workflow { rule: "major".into(), run: Ok("run-1".into()) };
    let top = on_top(APP, "Fix the tests");
    for option in [json!({}), json!({"include_edited": true})] {
        for (pr, commits, expected) in [
            (group(), vec![update("minor")], merged("own")),
            (group(), vec![update("minor"), top.clone()], started()),
            (group(), vec![update("major")], started()),
            // Its title still says how small it is: merged, as before.
            (single(), vec![update("minor"), top.clone()], merged("top")),
        ] {
            let hub = Hub::start().await;
            let rules = json!([merge, with(major.clone(), option.clone())]);
            hub.policy(json!({"rules": rules, "auto_merge": {"base_branches": ["staging"]}})).await;
            hub.commits(pr, &commits);
            let head = text(&commits.last().unwrap()["sha"]);
            hub.checks(&head, json!([check("t", "success")]));
            assert_eq!(hub.deliver("check_run", "d", &checked(&head)).await, [expected], "{option} {commits:?}");
        }
    }
}

/// The size is known now where it was not before. That alone must not let in
/// what somebody added, neither to a merge nor to a workflow for small updates.
#[tokio::test]
async fn small_updates_are_no_more_than_before() {
    let hub = Hub::start().await;
    let small = json!({"name": "small", "events": ["check_run"], "update_types": ["patch", "minor"],
        "action": "workflow", "workflow_id": "merge-small"});
    hub.policy(json!({ "rules": [small] })).await;
    hub.commits(group(), &[update("minor"), on_top("ada", "Rewrite everything")]);
    assert_eq!(hub.deliver("check_run", "edited", &checked("top")).await, [Outcome::Unmatched]);
    hub.commits(group(), &[update("minor")]);
    let started = Outcome::Workflow { rule: "small".into(), run: Ok("run-1".into()) };
    assert_eq!(hub.deliver("check_run", "plain", &checked("own")).await, [started]);

    let hub = Hub::start().await;
    let rule = json!({"name": "merge", "events": ["check_run"], "action": "auto_merge"});
    hub.policy(json!({"rules": [rule], "auto_merge": {"base_branches": ["staging"]}})).await;
    for (commits, merged) in [
        (vec![update("minor"), on_top("ada", "Rewrite everything")], Err("a major update is not auto-merged".into())),
        (vec![update("minor")], Ok("own".to_owned())),
    ] {
        hub.commits(group(), &commits);
        let head = text(&commits.last().unwrap()["sha"]);
        hub.checks(&head, json!([check("t", "success")]));
        let outcome = hub.deliver("check_run", &head, &checked(&head)).await;
        assert_eq!(outcome, [Outcome::Merge { rule: "merge".into(), merged }]);
    }
}
