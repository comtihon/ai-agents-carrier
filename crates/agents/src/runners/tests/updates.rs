use std::time::Duration;

use carrier_core::ports::MaintenanceJob;
use carrier_core::{json, Object};
use carrier_net::test_server::TestServer;
use chrono::Utc;

use super::*;
use crate::model::{ProxyRef, UpdateState};

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(super) const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn release(tag: &str) -> ProxyRef {
    ProxyRef { tag: tag.into(), sha: NEW.into(), set_by: None, set_at: None }
}

#[tokio::test(start_paused = true)]
async fn a_machine_is_asked_to_update_when_it_connects_and_once_per_build() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    let asked = world.updates.set_target(Some(&release("v1.2.3")), None).await.unwrap();
    assert_eq!(asked["r"], "offline; asked when it connects");
    let mut machine =
        connect(&world, &runner, json!({"commit": OLD, "updates": {"mode": "carrier", "supervised": true}})).await;
    let ask = next(&mut machine).await;
    assert_eq!((&ask["method"], &ask["params"]), (&json!("_proxy/update"), &json!({"ref": "v1.2.3", "sha": NEW})));
    say(&mut machine, json!({"id": ask["id"], "result": {"accepted": true, "state": "waiting"}})).await;
    let failed = json!({"state": "failed", "ref": "v1.2.3", "sha": NEW, "error": "npm"});
    say(&mut machine, json!({"method": "_proxy/update_status", "params": failed})).await;
    say(&mut machine, json!({"id": 1, "method": "sync"})).await;
    next(&mut machine).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    let status = || async { world.hub.runners.get("r").await.unwrap().unwrap().update_status.unwrap() };
    let failed = status().await;
    assert_eq!(
        (failed.state, failed.error.as_deref(), failed.from_commit.as_deref()),
        (UpdateState::Failed, Some("npm"), Some(OLD))
    );
    assert_eq!(world.updates.ask("r", false).await.unwrap(), "not asked again (failed)");
    drop(machine);
    let _machine = connect(&world, &runner, json!({"commit": NEW})).await;
    assert_eq!(world.updates.ask("r", false).await.unwrap(), "up to date");
    assert_eq!(status().await.state, UpdateState::Done);
}

#[tokio::test(start_paused = true)]
async fn machines_that_refuse_or_cannot_update() {
    for (register, answer, outcome, state) in [
        (json!({"updates": {"mode": "off"}}), None, "updates off on the machine", UpdateState::Refused),
        (
            json!({}),
            Some(json!({"error": {"message": "unknown method _proxy/update"}})),
            "unsupported",
            UpdateState::Unsupported,
        ),
        (json!({}), Some(json!({"error": {"message": "boom"}})), "failed: boom", UpdateState::Failed),
        (json!({}), Some(json!({"result": {"accepted": false, "reason": "no"}})), "refused", UpdateState::Refused),
        (json!({}), None, "no answer", UpdateState::Failed),
    ] {
        let world = world();
        let runner = add(&world, json!({"id": "r"})).await;
        let mut machine = connect(&world, &runner, register).await;
        let updates = world.updates.clone();
        let setting =
            tokio::spawn(
                async move { updates.set_target(Some(&release("v1.0.0")), Some(&["r".into()])).await.unwrap() },
            );
        if let Some(mut answer) = answer {
            answer["id"] = next(&mut machine).await["id"].clone();
            say(&mut machine, answer).await;
        }
        assert_eq!(setting.await.unwrap()["r"], outcome);
        assert_eq!(world.hub.runners.get("r").await.unwrap().unwrap().update_status.unwrap().state, state);
    }
}

#[tokio::test(start_paused = true)]
async fn a_machine_whose_owner_turned_updates_on_is_asked_again() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    world.updates.set_target(Some(&release("v1.2.3")), None).await.unwrap();
    let with = |mode: &str| json!({"commit": OLD, "updates": {"mode": mode, "supervised": true}});
    let machine = connect(&world, &runner, with("off")).await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    let status = world.hub.runners.get("r").await.unwrap().unwrap().update_status.unwrap();
    assert_eq!(status.state, UpdateState::Refused);
    drop(machine);
    let mut machine = connect(&world, &runner, with("carrier")).await;
    assert_eq!(next(&mut machine).await["method"], "_proxy/update");
}

#[tokio::test]
async fn releases_are_tags_with_a_commit() {
    let github = TestServer::with(|request| match request {
        r if r.starts_with("GET /repos/o/proxy/commits/v1.2.3 ") => (200, json!({"sha": NEW})),
        _ => (404, json!({})),
    })
    .await;
    let world = world_with(&github.url());
    assert_eq!(world.updates.resolve("v1.2.3", None).await.unwrap(), ("v1.2.3".into(), NEW.into()));
    assert_eq!(world.updates.resolve("v1.2.3", Some(OLD)).await.unwrap().1, OLD);
    for (tag, sha, says) in [
        ("main", None, "branches are not allowed"),
        ("v1.2.3", Some("abc"), "40-character"),
        ("v9.9.9", None, "has no tag"),
    ] {
        assert!(world.updates.resolve(tag, sha).await.unwrap_err().to_string().contains(says));
    }
}

#[tokio::test]
async fn new_releases_become_the_default_once_they_have_soaked() {
    let found = |tag: &str, author: &str, published: chrono::DateTime<Utc>| json!({"tag_name": tag, "author": {"login": author}, "published_at": published, "draft": false, "prerelease": false});
    let now = Utc::now();
    let old = now - chrono::TimeDelta::hours(2);
    for (answer, status, result) in [
        (found("v1.1.0", "bot", old), 200, "applied"),
        (found("v1.1.0", "bot", now), 200, "soaking"),
        (found("v1.1.0", "someone", old), 200, "skipped"),
        (found("v1.1.0-rc1", "bot", old), 200, "skipped"),
        (found("v0.9.0", "bot", old), 200, "current"),
        (json!({}), 404, "no_release"),
        (json!({}), 500, "error"),
    ] {
        let github = TestServer::with(move |request| match request {
            r if r.contains("/commits/") => (200, json!({"sha": NEW})),
            _ => (status, answer.clone()),
        })
        .await;
        let world = world_with(&github.url());
        add(&world, json!({"id": "follows"})).await;
        add(&world, json!({"id": "stays", "proxy_auto_update": false})).await;
        world.updates.set_target(Some(&release("v1.0.0")), None).await.unwrap();
        let soak = Duration::from_secs(3600);
        let policy =
            ReleasePolicy { enabled: true, staging: false, soak, require_bot: true, bot_logins: vec!["bot".into()] };
        let watch = ReleaseWatch::new(world.updates.clone(), policy);
        let state = watch.run(Object::new()).await.unwrap();
        assert_eq!(state["result"], result, "{state}");
        if result == "applied" {
            assert_eq!(state["asked"], json!({"follows": "offline; asked when it connects"}));
            assert_eq!(world.updates.default_release().await.unwrap().unwrap().tag, "v1.1.0");
            // Moved back by hand: it stays there.
            world.updates.set_target(Some(&release("v1.0.0")), None).await.unwrap();
            assert_eq!(watch.run(Object::new()).await.unwrap()["message"], "v1.1.0 was already applied");
        }
    }
}

#[tokio::test]
async fn the_staging_channel_takes_the_newest_build_of_staging() {
    let old = Utc::now() - chrono::TimeDelta::hours(2);
    let build = |tag: &str, prerelease: bool, draft: bool| json!({"tag_name": tag, "author": {"login": "bot"}, "published_at": old, "draft": draft, "prerelease": prerelease});
    let builds = json!([
        build("v1.1.0-staging.9", true, false),
        build("v1.1.0-staging.12", true, false),
        build("v1.0.9-staging.30", true, false),
        build("v1.2.0-rc1", true, false),
        build("v1.3.0-staging.1", true, true),
        build("v1.4.0", false, false),
    ]);
    let releases = json!([build("v1.4.0", false, false)]);
    for (answer, default, result, tag) in [
        (&builds, "v1.0.0", "applied", "v1.1.0-staging.12"),
        (&builds, "v1.1.0-staging.9", "applied", "v1.1.0-staging.12"),
        // The release of that number came after its staging builds.
        (&builds, "v1.1.0", "current", "v1.1.0"),
        (&releases, "v1.0.0", "no_release", "v1.0.0"),
    ] {
        let answer = answer.clone();
        let github = TestServer::with(move |request| match request {
            r if r.contains("/commits/") => (200, json!({"sha": NEW})),
            r if r.contains("/releases?") => (200, answer.clone()),
            _ => (500, json!({})),
        })
        .await;
        let world = world_with(&github.url());
        world.updates.set_target(Some(&release(default)), None).await.unwrap();
        let policy = ReleasePolicy {
            enabled: true,
            staging: true,
            soak: Duration::from_secs(3600),
            require_bot: true,
            bot_logins: vec!["bot".into()],
        };
        let state = ReleaseWatch::new(world.updates.clone(), policy).run(Object::new()).await.unwrap();
        assert_eq!(state["result"], result, "{default}: {state}");
        assert_eq!(world.updates.default_release().await.unwrap().unwrap().tag, tag);
    }
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_keeps_registering_is_asked_once() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    world.updates.set_target(Some(&release("v1.2.3")), None).await.unwrap();
    let old = json!({"commit": OLD});
    let mut machine = connect(&world, &runner, old.clone()).await;
    for _ in 0..5 {
        say(&mut machine, json!({"id": "again", "method": "_proxy/register", "params": old})).await;
    }
    let (mut asked, mut answered) = (0, 0);
    while let Ok(message) = tokio::time::timeout(Duration::from_secs(5), next(&mut machine)).await {
        asked += u32::from(message["method"] == "_proxy/update");
        answered += u32::from(message["id"] == "again");
    }
    assert_eq!((asked, answered), (1, 5));
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_went_back_is_not_sent_forth_again() {
    let world = world();
    let runner = add(&world, json!({"id": "r"})).await;
    world.updates.set_target(Some(&release("v1.2.3")), None).await.unwrap();
    let old = json!({"commit": OLD});
    let told = |state: &str| {
        let params = json!({"state": state, "ref": "v1.2.3", "sha": NEW, "error": "rolled back"});
        json!({"method": "_proxy/update_status", "params": params})
    };
    let mut machine = connect(&world, &runner, old.clone()).await;
    let ask = next(&mut machine).await;
    say(&mut machine, json!({"id": ask["id"], "result": {"accepted": true, "state": "accepted"}})).await;
    say(&mut machine, told("restarting")).await;
    say(&mut machine, json!({"id": 1, "method": "sync"})).await;
    next(&mut machine).await;
    drop(machine);

    // The new build failed, which it says a moment after it is back.
    let mut machine = connect(&world, &runner, old).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    say(&mut machine, told("failed")).await;
    let quiet = tokio::time::timeout(Duration::from_secs(60), next(&mut machine)).await;
    assert!(quiet.is_err(), "asked again: {quiet:?}");
    let status = world.hub.runners.get("r").await.unwrap().unwrap().update_status.unwrap();
    assert_eq!(status.state, UpdateState::Failed);
}

#[tokio::test]
async fn the_watcher_never_undoes_a_choice() {
    let world = world();
    let (old, chosen, new) = (release("v1.0.0"), release("v0.9.0"), release("v1.1.0"));
    // None was set when the watcher looked.
    world.updates.set_target(Some(&chosen), None).await.unwrap();
    assert_eq!(world.updates.replace_default(None, &new).await.unwrap(), None);
    assert_eq!(world.updates.replace_default(Some(&old), &new).await.unwrap(), None);
    assert_eq!(world.updates.default_release().await.unwrap().unwrap().tag, "v0.9.0");
    assert!(world.updates.replace_default(Some(&chosen), &new).await.unwrap().is_some());
    assert_eq!(world.updates.default_release().await.unwrap().unwrap().tag, "v1.1.0");
}
