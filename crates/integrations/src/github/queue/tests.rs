use carrier_core::json;

use super::*;
use crate::github::fixture::{check, pull, running, with, Hub, REPO};
use crate::github::policy::deciding_files;

pub(super) const CI: &str = "api-ci";
pub(super) const BOT: &str = "carrier-test[bot]";
const RULES: Rules<'static> = Rules {
    base: "staging",
    required_checks: &[CI],
    required_app: "google-cloud-build",
    own_slug: "carrier-test",
    without_approval: Unapproved::Minor,
    approval_for: &[],
    person_for: &[],
};
pub(super) const MINOR: &str =
    "Bumps x from 1.0.0 to 1.1.0.\n- dependency-name: x\n  update-type: version-update:semver-minor";
pub(super) const MAJOR: &str =
    "Bumps x from 1.0.0 to 2.0.0.\n- dependency-name: x\n  update-type: version-update:semver-major";

pub(super) fn ci(conclusion: &str) -> Value {
    with(check(CI, conclusion), json!({"app": {"slug": "google-cloud-build"}}))
}

fn commit(sha: &str, login: &str, parents: &[&str], message: &str) -> Value {
    let parents: Vec<Value> = parents.iter().map(|sha| json!({"sha": sha})).collect();
    json!({"sha": sha, "parents": parents, "author": {"login": login}, "committer": {"login": "web-flow"},
        "commit": {"message": message, "verification": {"verified": true},
            "committer": {"date": "2026-12-29T10:00:00Z"}}})
}

pub(super) fn update(message: &str) -> Value {
    commit("abc1", DEPENDABOT, &["0"], message)
}

/// The base branch at `tip` merged into `before`.
fn merge(sha: &str, before: &str, login: &str) -> Value {
    commit(sha, login, &[before, "tip"], "Merge branch 'staging'")
}

fn just_now(mut commit: Value) -> Value {
    commit["commit"]["committer"]["date"] = json!(Utc::now().to_rfc3339());
    commit
}

fn file(line: &str) -> Value {
    let patch = format!("@@ -1 +1 @@ [[package]]\n-1.0.0\n{line}");
    json!({"filename": "uv.lock", "status": "modified", "sha": "blob", "patch": patch})
}

pub(super) fn labelled(by: &str) -> Value {
    json!({"event": "labeled", "label": {"name": "carrier-approved"}, "actor": {"login": by}})
}

fn record(head: &str) -> Value {
    let body = format!("<!-- carrier:approved head={head} base=staging -->\ntext");
    json!({"user": {"login": BOT}, "body": body, "created_at": "1", "updated_at": "1"})
}

/// Pull request 7 with these commits, green, up to date and without a label.
pub(super) struct World(pub Hub);

impl World {
    pub async fn new(commits: &[Value]) -> Self {
        let world = Self(Hub::start().await);
        let head = text(&commits.last().unwrap()["sha"]);
        world.0.api.on(&format!("GET {REPO}/pulls/7/commits"), 200, json!(commits));
        world.0.checks(&head, json!([ci("success"), check("other", "skipped")]));
        world.pull(json!({"commits": commits.len(), "changed_files": 1}), &head);
        world.files(json!([file("+1.1.0")]));
        // The base branch contains `tip`, and the merges of it change what the update did.
        world.0.compared_since("tip", "tip", "staging", 0);
        for sha in ["abc1", "abc2", "abc3"] {
            world.brings(sha, file("+1.1.0"));
        }
        world
    }

    /// An update that carrier has to approve, and approved at `head`.
    pub async fn approved(commits: &[Value], head: &str) -> Self {
        let world = Self::new(commits).await;
        world.change(json!({"labels": [{"name": "carrier-approved"}]})).await;
        world.0.api.on(&format!("GET {REPO}/issues/7/events"), 200, json!([labelled(BOT)]));
        world.comments(json!([record(head)]));
        world
    }

    fn pull(&self, changes: Value, head: &str) {
        let mut pr = with(pull(), changes);
        pr["head"]["sha"] = json!(head);
        self.0.api.on(&format!("GET {REPO}/pulls/7"), 200, pr);
    }

    pub async fn change(&self, changes: Value) {
        let client = self.client().await;
        let pr = client.pull(&Repo::parse("acme/api").unwrap(), 7).await.unwrap();
        self.0.api.on(&format!("GET {REPO}/pulls/7"), 200, with(pr, changes));
    }

    fn files(&self, files: Value) {
        self.0.api.on(&format!("GET {REPO}/pulls/7/files"), 200, files);
    }

    fn comments(&self, comments: Value) {
        self.0.api.on(&format!("GET {REPO}/issues/7/comments"), 200, comments);
    }

    /// What `sha` changes compared to `tip`.
    fn brings(&self, sha: &str, file: Value) {
        self.0.api.on(&format!("GET {REPO}/compare/tip...{sha}"), 200, json!({"files": [file]}));
    }

    async fn client(&self) -> Installation {
        self.0.github.client(42).await.unwrap()
    }

    async fn look(&self) -> Decision {
        self.look_by(&Rules { person_for: &deciding_files(), ..RULES }).await
    }

    async fn look_by(&self, rules: &Rules<'_>) -> Decision {
        let found = look(&self.client().await, &Repo::parse("acme/api").unwrap(), 7, rules).await.unwrap();
        assert!(self.0.writes().await.is_empty(), "looking changes nothing");
        found
    }

    async fn is_left(&self, why: &str) {
        match self.look().await {
            Decision::Leave(reason) if reason.contains(why) => {}
            other => panic!("expected to be left because of '{why}': {other:?}"),
        }
    }

    async fn is_merged(&self, at: &str) {
        match self.look().await {
            Decision::Merge { head, .. } if head == at => {}
            other => panic!("expected a merge at {at}: {other:?}"),
        }
    }

    async fn is_asked_again(&self) {
        let found = self.look().await;
        assert!(matches!(found, Decision::AskAgain(_)), "{found:?}");
    }
}

#[tokio::test]
async fn a_plain_update_goes_in() {
    World::new(&[update(MINOR)]).await.is_merged("abc1").await;
    World::new(&[update(MAJOR)]).await.is_left("carrier has not approved it").await;
}

#[tokio::test]
async fn only_open_updates_for_the_branch_count() {
    let world = World::new(&[update(MINOR)]).await;
    let client = world.client().await;
    let whole = client.pull(&Repo::parse("acme/api").unwrap(), 7).await.unwrap();
    let head = |repo: &str| json!({"ref": "x", "sha": "abc1", "repo": {"full_name": repo}});
    for (changes, why) in [
        (json!({"state": "closed"}), "closed"),
        (json!({"merged": true}), "merged"),
        (json!({"draft": true}), "draft"),
        (json!({"draft": null}), "draft"),
        (json!({"user": {"login": "ada"}}), "neither"),
        (json!({"user": null}), "neither"),
        (json!({"user": {"login": BOT}}), "neither"),
        (json!({"base": {"ref": "main"}}), "goes into 'main'"),
        (json!({"head": head("ada/api")}), "another repository"),
        (json!({"head": {"ref": "x", "sha": "abc1", "repo": null}}), "another repository"),
        (json!({"mergeable": false}), "conflicts"),
        (json!({"mergeable": null}), "conflicts"),
        (json!({"commits": 2}), "all of its commits"),
        (json!({"head": {"ref": "x", "sha": "abc9", "repo": {"full_name": "acme/api"}}}), "all of its commits"),
        (json!({"changed_files": 2}), "all of its files"),
        (json!({"labels": [{"name": "needs_human"}]}), "needs_human"),
        (json!({"labels": [{"name": "carrier-needs-human"}]}), "carrier-needs-human"),
        (json!({"labels": [{"name": "carrier-fixing"}]}), "carrier-fixing"),
        (json!({"labels": [{"name": "carrier-waiting"}]}), "carrier-waiting"),
    ] {
        world.0.api.on(&format!("GET {REPO}/pulls/7"), 200, with(whole.clone(), changes));
        world.is_left(why).await;
    }
}

#[tokio::test]
async fn nothing_goes_into_main() {
    for base in ["main", "master"] {
        let world = World::new(&[update(MINOR)]).await;
        world.change(json!({"base": {"ref": base}})).await;
        let found = world.look_by(&Rules { base, ..RULES }).await;
        assert!(matches!(&found, Decision::Leave(why) if why.contains("by itself")), "{found:?}");
    }
}

#[tokio::test]
async fn every_check_has_to_be_green() {
    let world = World::new(&[update(MINOR)]).await;
    let begun = with(running(CI), json!({"app": {"slug": "google-cloud-build"}}));
    for (runs, why) in [
        (json!([]), "not reported"),
        (json!([check(CI, "success")]), "not reported"), // of another App
        (json!([begun]), "still running"),
        (json!([ci("success"), running("other")]), "still running"),
        (json!([ci("failure")]), "is red"),
        (json!([ci("skipped")]), "is red"),
        (json!([ci("success"), check("other", "failure")]), "is red"),
        (json!([ci("success"), check(CI, "neutral")]), "is red"),
    ] {
        world.0.checks("abc1", runs);
        world.is_left(why).await;
    }
    world.0.checks("abc1", json!([ci("success")]));
    let status = |state: &str| json!({"total_count": 1, "statuses": [{"context": "lint", "state": state}]});
    for (state, why) in [("failure", "is red"), ("pending", "still running")] {
        world.0.status("abc1", status(state));
        world.is_left(why).await;
    }
    world.0.status("abc1", json!({"total_count": 99, "statuses": [{"context": "lint", "state": "success"}]}));
    world.is_left("all of its checks").await;
    world.0.status("abc1", status("success"));
    world.is_merged("abc1").await;
}

#[tokio::test]
async fn nobody_can_pass_for_dependabot() {
    let mut unsigned = update(MINOR);
    unsigned["commit"]["verification"]["verified"] = json!(false);
    for first in [
        unsigned,
        commit("abc1", "ada", &["0"], MINOR),
        with(update(MINOR), json!({"committer": {"login": "ada"}})),
        with(update(MINOR), json!({"author": null})),
    ] {
        World::new(&[first]).await.is_left("not Dependabot's").await;
    }
    World::new(&[update(MINOR), commit("abc2", DEPENDABOT, &["abc1"], MINOR)]).await.is_left("not Dependabot's").await;
}

#[tokio::test]
async fn merges_of_the_base_branch_may_follow() {
    for by in ["github-actions[bot]", BOT] {
        let commits = [update(MINOR), merge("abc2", "abc1", by), merge("abc3", "abc2", by)];
        World::new(&commits).await.is_merged("abc3").await;
    }
}

/// Carrier's App also merges for agents, and GitHub signs that in the same way.
#[tokio::test]
async fn a_merge_that_brings_more_is_no_update_of_the_branch() {
    let after = |second: Value| [update(MINOR), second];
    let mut unsigned = merge("abc2", "abc1", BOT);
    unsigned["commit"]["verification"]["verified"] = json!(false);
    for second in [
        merge("abc2", "abc1", "ada"),
        unsigned,
        with(merge("abc2", "abc1", BOT), json!({"committer": {"login": "ada"}})),
        commit("abc2", BOT, &["abc1"], "Merge"),
        commit("abc2", BOT, &["tip", "abc1"], "Merge"),
        commit("abc2", BOT, &["abc1", "tip", "other"], "Merge"),
    ] {
        World::new(&after(second)).await.is_left("not Dependabot's").await;
    }
    // Another branch, which the base branch does not contain.
    let world = World::new(&after(merge("abc2", "abc1", BOT))).await;
    world.0.compared_since("older", "tip", "staging", 0);
    world.is_left("not Dependabot's").await;
    // The base branch, but with other files than a merge gives.
    let big = |sha: &str| json!({"filename": "uv.lock", "status": "modified", "sha": sha});
    let renamed = with(file("+1.1.0"), json!({"previous_filename": "old.lock"}));
    for (before, now, is_same) in [
        (file("+1.1.0"), file("+6.6.6"), false),
        (file("+1.1.0"), renamed, false),
        (file("+1.1.0"), with(file("+1.1.0"), json!({"filename": "poetry.lock"})), false),
        (big("one"), big("two"), false),
        (big("one"), big("one"), true),
        (json!({"filename": "uv.lock"}), json!({"filename": "uv.lock"}), false),
    ] {
        let world = World::new(&after(merge("abc2", "abc1", BOT))).await;
        world.brings("abc1", before.clone());
        world.brings("abc2", now.clone());
        let found = world.look().await;
        assert_eq!(matches!(found, Decision::Merge { .. }), is_same, "{before} {now}: {found:?}");
    }
}

#[tokio::test]
async fn a_merge_may_not_move_lines_in_a_file_the_base_branch_left_alone() {
    let world = World::approved(&[update(MAJOR), merge("abc2", "abc1", BOT)], "abc1").await;
    let compare = |range: &str, files: Value| {
        let answer = json!({"files": files, "merge_base_commit": {"sha": "0"}});
        world.0.api.on(&format!("GET {REPO}/compare/{range}"), 200, answer);
    };
    compare("tip...abc1", json!([file("+1.1.0")]));
    compare("tip...abc2", json!([with(file("+1.1.0"), json!({"sha": "other"}))]));
    compare("0...tip", json!([{"filename": "README.md"}]));
    world.is_asked_again().await;
    compare("0...tip", json!([{"filename": "uv.lock"}]));
    world.is_merged("abc2").await;

    // Of a big file GitHub shows no lines: carrier looks again.
    let big = |sha: &str| json!([{"filename": "uv.lock", "status": "modified", "sha": sha}]);
    compare("tip...abc1", big("blob"));
    compare("tip...abc2", big("other"));
    world.is_asked_again().await;
    compare("tip...abc2", big("blob"));
    world.is_merged("abc2").await;
}

#[tokio::test]
async fn a_commit_that_github_forgot_is_looked_at_again() {
    for status in [404, 422] {
        let world = World::approved(&[update(MAJOR)], "gone").await;
        world.0.api.on(&format!("GET {REPO}/commits/gone"), status, json!({"message": "No commit found"}));
        world.is_asked_again().await;
    }
}

#[tokio::test]
async fn the_others_wait_an_hour_at_most() {
    let updated = |last: Value| [update(MINOR), last];
    let old = merge("abc2", "abc1", BOT);
    for (last, waits) in [(just_now(old.clone()), true), (old, false)] {
        let world = World::new(&updated(last)).await;
        for runs in [json!([]), json!([ci("success"), running("other")]), json!([check("other", "failure")])] {
            world.0.checks("abc2", runs.clone());
            let found = world.look().await;
            assert_eq!(matches!(found, Decision::Wait(_)), waits, "{runs}: {found:?}");
        }
        world.0.checks("abc2", json!([ci("failure")]));
        world.is_left("is red").await;
    }
    // Nobody waits for one that was not brought up to date.
    let world = World::new(&[just_now(update(MINOR))]).await;
    world.0.checks("abc1", json!([]));
    world.is_left("not reported").await;
}

#[tokio::test]
async fn an_approval_is_about_one_commit() {
    let updated = [update(MAJOR), merge("abc2", "abc1", BOT), merge("abc3", "abc2", BOT)];
    World::approved(&[update(MAJOR)], "abc1").await.is_merged("abc1").await;
    // Alone, or with the base branch in it.
    for seen in ["abc1", "abc2", "abc3"] {
        World::approved(&updated, seen).await.is_merged("abc3").await;
    }
    let world = World::approved(&updated, "abc1").await;
    world.brings("abc2", file("+6.6.6"));
    world.is_asked_again().await;

    let world = World::approved(&[update(MAJOR)], "abc1").await;
    let other_base = json!({"user": {"login": BOT}, "body": "<!-- carrier:approved head=abc1 base=main -->"});
    world.comments(json!([other_base]));
    world.is_asked_again().await;
    for (comments, why) in [
        (json!([]), "is missing"),
        (json!([with(record("abc1"), json!({"user": {"login": "ada"}}))]), "is missing"),
        (json!([with(record("abc1"), json!({"updated_at": "2"}))]), "edited"),
        (json!([with(record("abc9"), json!({"updated_at": "2"}))]), "edited"),
    ] {
        world.comments(comments);
        world.is_left(why).await;
    }
    world.comments(json!([record("abc1")]));
    for events in [json!([]), json!([labelled("ada")]), json!([labelled(BOT), labelled("ada")])] {
        world.0.api.on(&format!("GET {REPO}/issues/7/events"), 200, events);
        world.is_left("did not add the label").await;
    }
    world.0.api.on(&format!("GET {REPO}/issues/7/events"), 200, json!(vec![labelled(BOT); PAGE]));
    world.is_left("all of its events").await;
}

#[tokio::test]
async fn dependabot_may_move_what_carrier_approved() {
    let whole = |line: &str| with(update(MAJOR), json!({"files": [file(line)]}));
    let mut moved = whole("+2.0.0");
    moved["files"][0]["patch"] = json!("@@ -40 +40 @@\n a neighbour another update changed\n-1.0.0\n+2.0.0");
    let mut unsigned = whole("+2.0.0");
    unsigned["commit"]["verification"]["verified"] = json!(false);
    for (new, is_same) in [
        (moved, true),
        (whole("+3.0.0"), false),
        (unsigned, false),
        (with(whole("+2.0.0"), json!({"author": {"login": "ada"}})), false),
        (with(whole("+2.0.0"), json!({"parents": [{"sha": "0"}, {"sha": "1"}]})), false),
        (with(whole("+2.0.0"), json!({"files": []})), false),
        (with(whole("+2.0.0"), json!({"files": [{"filename": "uv.lock", "sha": "blob"}]})), false),
    ] {
        let world = World::approved(&[update(MAJOR)], "0ld").await;
        world.0.api.on(&format!("GET {REPO}/commits/0ld"), 200, whole("+2.0.0"));
        world.0.api.on(&format!("GET {REPO}/commits/abc1"), 200, new.clone());
        if is_same {
            world.is_merged("abc1").await;
        } else {
            world.is_asked_again().await;
        }
    }
}

#[tokio::test]
async fn what_became_red_goes_back_to_carrier() {
    let red = json!([ci("failure")]);
    let world = World::approved(&[update(MAJOR)], "abc1").await;
    world.0.checks("abc1", red.clone());
    // Carrier approved this very commit: only a person can tell what is wrong.
    world.is_left("is red").await;
    world.comments(json!([record("abc9")]));
    world.is_asked_again().await;
    world.comments(json!([with(record("abc9"), json!({"updated_at": "2"}))]));
    world.is_left("is red").await;

    let world = World::approved(&[update(MAJOR), merge("abc2", "abc1", BOT)], "abc2").await;
    world.0.checks("abc2", red);
    world.is_asked_again().await;
}

#[tokio::test]
async fn a_repair_needs_the_approval() {
    let repair = json!({"user": {"login": BOT}, "head": {"ref": "carrier/fix-base-tip-1", "sha": "abc1",
        "repo": {"full_name": "acme/api"}}});
    let fix = [commit("abc1", BOT, &["0"], "Fix the build")];
    let world = World::approved(&fix, "abc1").await;
    world.change(repair.clone()).await;
    world.is_merged("abc1").await;
    let world = World::new(&fix).await;
    world.change(repair.clone()).await;
    world.is_left("it repairs staging, and carrier has not approved it").await;
    world.change(json!({"user": {"login": "ada"}})).await;
    world.is_left("neither").await;
}

async fn says(world: &World, rules: &Rules<'_>) -> String {
    match world.look_by(rules).await {
        Decision::Merge { .. } => "merge".into(),
        Decision::Leave(why) | Decision::Wait(why) | Decision::AskAgain(why) => why,
    }
}

#[tokio::test]
async fn the_policy_says_how_big_an_update_goes_in_unapproved() {
    let patch = MINOR.replace("1.1.0", "1.0.1").replace("semver-minor", "semver-patch");
    let plain = World::new(&[update(MINOR)]).await;
    let small = World::new(&[update(&patch)]).await;
    let approved = World::approved(&[update(MINOR)], "abc1").await;
    for (largest, of_minor, of_patch) in [
        (Unapproved::Minor, "merge", "merge"),
        (Unapproved::Patch, "a minor update is more than without_approval", "merge"),
        (Unapproved::None, "a minor update is more than without_approval", "a patch update is more"),
    ] {
        let rules = Rules { without_approval: largest, ..RULES };
        for (world, expected) in [(&plain, of_minor), (&small, of_patch), (&approved, "merge")] {
            let found = says(world, &rules).await;
            assert!(found.contains(expected), "{largest:?}: {found}");
        }
    }
}

#[tokio::test]
async fn listed_dependencies_always_need_the_approval() {
    let group = "Updates `x` from 1.0.0 to 1.0.1\nUpdates `docker.io/library/Postgres` from 17.1 to 17.2\n\
                 - dependency-name: x\n  update-type: version-update:semver-patch\n\
                 - dependency-name: docker.io/library/Postgres\n  update-type: version-update:semver-minor";
    let listed = ["postgres".to_owned(), "zitadel*".to_owned()];
    let rules = Rules { approval_for: &listed, ..RULES };
    let world = World::new(&[update(group)]).await;
    assert!(says(&world, &rules).await.contains("which is in approval_for"));
    assert_eq!(says(&world, &RULES).await, "merge");
    let cut = group.replace("- dependency-name: docker.io/library/Postgres\n", "");
    assert!(says(&World::new(&[update(&cut)]).await, &rules).await.contains("which is in approval_for"));
    assert_eq!(says(&World::approved(&[update(group)], "abc1").await, &rules).await, "merge");
    assert_eq!(says(&World::new(&[update(MINOR)]).await, &rules).await, "merge", "x is not listed");
}

#[tokio::test]
async fn the_policy_says_which_files_wait_for_a_person() {
    let world = World::approved(&[update(MAJOR)], "abc1").await;
    let listed = ["cloudbuild-ci.yaml".to_owned(), ".github/workflows/*".to_owned()];
    let rules = Rules { person_for: &listed, ..RULES };
    for (name, expected) in [
        ("cloudbuild-ci.yaml", "it changes 'cloudbuild-ci.yaml', which is in person_for"),
        (".github/workflows/deep/ci.yml", "which is in person_for"),
        ("app/cloudbuild-ci.yaml", "merge"),
        (".github/scripts/dependabot_merge.py", "merge"),
    ] {
        world.files(json!([with(file("+1"), json!({"filename": name}))]));
        let found = says(&world, &rules).await;
        assert!(found.contains(expected), "{name}: {found}");
    }
}

#[tokio::test]
async fn a_person_merges_what_decides_about_merging() {
    let named = |name: &str| json!([with(file("+1"), json!({"filename": name}))]);
    let moved = json!([with(file("+1"), json!({"previous_filename": ".github/workflows/dependabot-merge.yml"}))]);
    for files in [
        named(".github/scripts/dependabot_merge.py"),
        named(".github/workflows/dependabot-merge.yml"),
        named(".github/workflows/carrier-approved.yml"),
        moved,
    ] {
        for world in [World::new(&[update(MINOR)]).await, World::approved(&[update(MAJOR)], "abc1").await] {
            world.files(files.clone());
            world.is_left("a person merges it").await;
        }
    }
    let world = World::new(&[update(MINOR)]).await;
    world.files(named(".github/workflows/ci.yml"));
    world.is_merged("abc1").await;
}
