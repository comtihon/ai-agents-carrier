use carrier_core::model::{Run, RunStatus};

use super::super::tests::{ci, update, World, BOT, CI, MAJOR, MINOR};
use super::*;
use crate::github::fixture::{check, pull, running, with, REPO};
use crate::github::policy::{deciding_files, Unapproved};
use crate::shared::settings::IntegrationDoc;

fn policy(mode: &str) -> Value {
    let rule = json!({"name": "fix", "events": ["check_run"], "action": "workflow", "workflow_id": "fix"});
    let api = json!({"repository": "acme/api", "required_checks": [CI]});
    json!({"rules": [rule], "merge_queue": {"mode": mode, "repositories": [api]}})
}

/// `world` with `staging` at `tip`, built by green checks, and pull request 7 listed.
async fn queued(world: World) -> World {
    let hub = &world.0;
    hub.policy(policy("dry_run")).await;
    hub.api.on(&format!("GET {REPO}/git/ref/heads/staging"), 200, json!({"object": {"sha": "tip"}}));
    hub.checks("tip", json!([ci("success"), check("Dependabot", "failure")]));
    hub.compared_since("tip", "tip", "abc1", 0);
    list(&world, &[json!({})]);
    world
}

/// Lists these as open; none but number 7 can be read.
fn list(world: &World, changes: &[Value]) {
    let listed: Vec<Value> = changes
        .iter()
        .map(|change| with(with(pull(), json!({"user": {"login": DEPENDABOT}})), change.clone()))
        .collect();
    world.0.api.on(&format!("GET {REPO}/pulls"), 200, json!(listed));
}

async fn pass(world: &World) -> Value {
    let found = MergeQueueJob::new(world.0.router.clone()).run(Object::new()).await.unwrap();
    assert!(world.0.writes().await.is_empty(), "a dry run changes nothing");
    found
}

async fn step(world: &World) -> (String, Value) {
    let report = pass(world).await["repositories"][0].clone();
    (text(&report["step"]), report)
}

#[tokio::test]
async fn it_says_what_it_would_merge() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let found = pass(&world).await;
    assert_eq!((&found["mode"], &found["would_merge"]), (&json!("dry_run"), &json!(1)), "{found}");
    assert_eq!(found["repositories"][0]["number"], 7);
    // Without the tip of the branch nobody knows whether both work together.
    world.0.compared_since("older", "tip", "abc1", 1);
    assert_eq!(step(&world).await.0, "update_branch");
}

#[tokio::test]
async fn off_asks_nothing() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    world.0.policy(policy("off")).await;
    assert_eq!(pass(&world).await, json!({"mode": "off"}));
    assert!(world.0.api.calls("").await.iter().all(|call| !call.contains(REPO)));
}

#[tokio::test]
async fn a_branch_that_is_not_settled_comes_first() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let of_app = |run: Value| with(run, json!({"app": {"slug": "google-cloud-build"}}));
    world.0.checks("tip", json!([of_app(running("deploy"))]));
    assert_eq!(step(&world).await.0, "wait");
    world.0.checks("tip", json!([ci("failure")]));
    let (found, report) = step(&world).await;
    assert_eq!(found, "nothing");
    assert!(text(&report["why"]).contains("is red"), "{report}");
    // Its repair may go on.
    list(&world, &[json!({"user": {"login": BOT}, "head": {"ref": format!("{}x", base::BRANCH), "sha": "abc1"}})]);
    let (_, report) = step(&world).await;
    assert_eq!(report["number"], 7, "{report}");
}

#[tokio::test]
async fn a_new_commit_of_the_branch_waits_for_its_build() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    world.0.checks("tip", json!([check("Dependabot", "success")]));
    let minutes_ago = |minutes| json!({"date": (Utc::now() - TimeDelta::minutes(minutes)).to_rfc3339()});
    for (committer, expected) in [(minutes_ago(1), "wait"), (json!({}), "wait"), (minutes_ago(11), "merge")] {
        let commit = json!({"commit": {"message": "Merge", "committer": committer}});
        world.0.api.on(&format!("GET {REPO}/commits/tip"), 200, commit);
        let (found, report) = step(&world).await;
        assert_eq!(found, expected, "{committer}: {report}");
    }
}

#[tokio::test]
async fn a_queue_of_a_newer_carrier_is_off_and_the_rules_stay() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let hub = &world.0;
    let is_policy = |doc: &&mut IntegrationDoc| doc.fields.contains_key("merge_queue");
    hub.settings.0.lock().unwrap().values_mut().find(is_policy).unwrap().fields["merge_queue"]["mode"] = json!("on");
    let policy = hub.github.policy().await.unwrap();
    assert_eq!((policy.rules.len(), policy.merge_queue.mode), (1, QueueMode::Off));
    assert_eq!(pass(&world).await, json!({"mode": "off"}));
}

#[tokio::test]
async fn the_job_that_looks_for_updates_says_nothing_about_the_branch() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let api = json!({"repository": "acme/api", "required_checks": ["rust", "image"], "required_app": "github-actions"});
    let queue = json!({"mode": "dry_run", "repositories": [api]});
    world.0.policy(json!({"merge_queue": queue})).await;
    let actions =
        |name: &str, conclusion: &str| with(check(name, conclusion), json!({"app": {"slug": "github-actions"}}));
    world.0.checks("tip", json!([actions("rust", "success"), actions("Dependabot", "failure")]));
    world.0.checks("abc1", json!([actions("rust", "success")]));
    let (found, report) = step(&world).await;
    assert_eq!(found, "nothing");
    assert_eq!(report["others"][0]["why"], "check 'image' has not reported yet");
    world.0.checks("abc1", json!([actions("rust", "success"), actions("image", "success")]));
    assert_eq!(step(&world).await.0, "merge");
}

#[tokio::test]
async fn one_that_cannot_be_read_or_moved_does_not_stop_the_next() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let approved = json!([{"name": "carrier-approved"}]);
    list(&world, &[json!({}), json!({"number": 3}), json!({"number": 9, "labels": approved})]);
    let (found, report) = step(&world).await;
    assert_eq!(found, "merge", "{report}");
    let others: Vec<_> = report["others"].as_array().unwrap().iter().map(|o| (&o["number"], &o["says"])).collect();
    assert_eq!(others, [(&json!(9), &json!("error")), (&json!(3), &json!("error"))], "approved ones come first");
}

#[tokio::test]
async fn what_is_nobodys_or_somebody_elses_is_not_read() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    list(
        &world,
        &[
            json!({"user": {"login": "ada"}}),
            json!({"draft": true}),
            json!({"base": {"ref": "main"}}),
            json!({"labels": [{"name": "carrier-fixing"}]}),
        ],
    );
    let (found, report) = step(&world).await;
    assert_eq!((found.as_str(), &report["why"]), ("nothing", &json!("no open update")));
}

#[tokio::test]
async fn a_run_that_works_on_it_is_left_alone() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let mut run = Run::new("r", "fix", "");
    run.status = RunStatus::Running;
    run.pr_head_dedup_key = Some(head_key("acme/api", 7, "abc1"));
    *world.0.starter.runs.0.lock().unwrap() = vec![run];
    let (found, report) = step(&world).await;
    assert_eq!((found.as_str(), &report["others"][0]["why"]), ("nothing", &json!("a run works on it")));
}

#[tokio::test]
async fn an_old_approval_is_asked_for_again() {
    let world = queued(World::approved(&[update(MAJOR)], "0ld").await).await;
    world.0.api.on(&format!("GET {REPO}/commits/0ld"), 404, json!({}));
    let (_, report) = step(&world).await;
    assert_eq!(report["others"][0]["says"], "ask_again", "{report}");
}

#[tokio::test]
async fn the_policy_names_repositories_and_no_production_branch() {
    let world = World::new(&[update(MINOR)]).await;
    let api = json!({"repository": "acme/api", "required_checks": [CI]});
    for (queue, why) in [
        (json!({"mode": "on"}), "unknown variant"),
        (json!({"repositories": [with(api.clone(), json!({"repository": "acme/*"}))]}), "owner/name"),
        (json!({"repositories": [with(api.clone(), json!({"base": "Main"}))]}), "never allowed"),
        (json!({"repositories": [with(api.clone(), json!({"base": "rel*"}))]}), "exact name"),
        (json!({"repositories": [with(api.clone(), json!({"required_checks": [" "]}))]}), "required_checks"),
        (json!({"repositories": [with(api.clone(), json!({"without_approval": "major"}))]}), "unknown variant"),
        (json!({"repositories": [with(api.clone(), json!({"person_for": null}))]}), "invalid type"),
        (json!({"repositories": [with(api.clone(), json!({"person_for": ["a", " "]}))]}), "empty path"),
        (json!({"repositories": [with(api.clone(), json!({"person_for": ["/ci.yaml"]}))]}), "begin at the top"),
        (json!({"repositories": [with(api.clone(), json!({"person_for": ["./.github/*"]}))]}), "begin at the top"),
        (json!({"approval_for": [""]}), "empty name"),
        (json!({"repositories": [api.clone(), with(api, json!({"repository": "Acme/API"}))]}), "twice"),
    ] {
        let body = json!({"merge_queue": queue});
        let error = world.0.github.save_policy(body.as_object().unwrap(), None).await.unwrap_err().to_string();
        assert!(error.contains(why), "{body}: {error}");
    }
}

#[tokio::test]
async fn what_the_policy_leaves_out_is_as_strict_as_before() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let read = || async { world.0.github.policy().await.unwrap().merge_queue.repositories.remove(0) };
    let queued = read().await;
    assert_eq!((queued.without_approval, queued.person_for), (Unapproved::Minor, deciding_files()));
    let mut none = policy("dry_run");
    none["merge_queue"]["repositories"][0]["person_for"] = json!([]);
    world.0.policy(none).await;
    assert!(read().await.person_for.is_empty(), "written down");
}

#[tokio::test]
async fn it_says_which_rule_stopped_an_update() {
    let world = queued(World::new(&[update(MINOR)]).await).await;
    let mut strict = policy("dry_run");
    strict["merge_queue"]["approval_for"] = json!(["x"]);
    world.0.policy(strict).await;
    let (_, report) = step(&world).await;
    let why = text(&report["others"][0]["why"]);
    assert_eq!(why, "it updates 'x', which is in approval_for, and carrier has not approved it");
}

#[tokio::test]
async fn a_page_that_does_not_know_the_queue_keeps_it() {
    let world = World::new(&[update(MINOR)]).await;
    world.0.policy(policy("dry_run")).await;
    world.0.policy(json!({"rules": []})).await;
    let kept = world.0.github.policy().await.unwrap().merge_queue;
    assert_eq!((kept.mode, kept.repositories.len()), (QueueMode::DryRun, 1));
    world.0.policy(json!({"merge_queue": {}})).await;
    assert_eq!(world.0.github.policy().await.unwrap().merge_queue.mode, QueueMode::Off);
}
