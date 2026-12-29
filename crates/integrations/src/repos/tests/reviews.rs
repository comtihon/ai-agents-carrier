//! Changes on both sides, and switching between the ways to sync.

use super::exports::{takes, team_of};
use super::*;

/// A two-way repository in step on `reviewer`, with an up-to-date clone.
async fn in_step() -> (Origin, World) {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    world.connect(&origin, takes("both")).await;
    git(&origin.work(), &["pull", "-q", "origin", "main"]).unwrap();
    (origin, world)
}

fn changed(text: &str) -> Value {
    with(reviewer(), "description", json!(text))
}

#[tokio::test]
async fn each_side_follows_the_other() {
    let (origin, world) = in_step().await;
    origin.write("agents/reviewer.yaml", &changed("from git"));
    origin.write("scripts/tidy.yaml", &json!({"id": "tidy", "name": "Tidy", "code": "x = 1"}));
    // Not a script of carrier's.
    origin.text("scripts/settings.yaml", "a: 1").push();
    world.put_agent("created", "here", team_of(None)).await;
    let status = world.sync().await;
    assert_eq!((status.state, status.problems.len(), status.pending), (SyncState::Ok, 0, 0));
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("from git"));
    assert_eq!(world.script("tidy").unwrap().code, "x = 1");
    assert!(origin.show("agents/created.yaml").is_ok());
    let source = world.agent("created").unwrap().source.unwrap();
    assert_eq!((source.repo_id.as_str(), source.mode.as_str()), ("market", "both"));

    git(&origin.work(), &["pull", "-q", "origin", "main"]).unwrap();
    origin.remove("agents/created.yaml").push();
    world.agents.delete("reviewer").await.unwrap();
    world.sync().await;
    assert!(world.agent("created").is_none());
    assert!(origin.show("agents/reviewer.yaml").is_err());
}

#[tokio::test]
async fn a_conflict_waits_and_overwrites_nothing() {
    let (origin, world) = in_step().await;
    origin.write("agents/reviewer.yaml", &changed("from git")).push();
    world.put_agent("reviewer", "from carrier", team_of(None)).await;
    for _ in 0..2 {
        let status = world.sync().await;
        assert_eq!(status.conflicts.len(), 1);
        assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("from carrier"));
        assert!(origin.show("agents/reviewer.yaml").unwrap().contains("from git"));
    }
    assert_eq!(world.state(&admin(), "agent", "reviewer").await.unwrap().state, BackupState::Conflict);
    let service = &world.service;
    assert!(service.conflict_view(&user("u", "U", false), "market", "agent:reviewer").await.is_err());
    assert!(service.conflict_view(&admin(), "market", "agent:other").await.is_err());
    let view = service.conflict_view(&admin(), "market", "agent:reviewer").await.unwrap();
    assert!(view.git.unwrap().contains("from git") && view.carrier.unwrap().contains("from carrier"));
}

#[tokio::test]
async fn a_conflict_is_resolved_either_way() {
    for (keep, left) in [(Keep::Git, "from git"), (Keep::Carrier, "from carrier")] {
        let (origin, world) = in_step().await;
        origin.write("agents/reviewer.yaml", &changed("from git")).push();
        world.put_agent("reviewer", "from carrier", team_of(None)).await;
        world.sync().await;
        let view = world.service.resolve(&admin(), "market", "agent:reviewer", keep).await.unwrap();
        assert_eq!(view.status.conflicts, []);
        assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some(left));
        assert!(origin.show("agents/reviewer.yaml").unwrap().contains(left));
        assert_eq!(world.sync().await.conflicts, []);
    }
}

#[tokio::test]
async fn deleted_on_one_side_and_changed_on_the_other_is_a_conflict() {
    let (origin, world) = in_step().await;
    origin.remove("agents/reviewer.yaml").push();
    world.put_agent("reviewer", "from carrier", team_of(None)).await;
    assert_eq!(world.sync().await.conflicts.len(), 1);
    assert!(world.agent("reviewer").is_some());
    world.service.resolve(&admin(), "market", "agent:reviewer", Keep::Git).await.unwrap();
    assert!(world.agent("reviewer").is_none());

    let (origin, world) = in_step().await;
    origin.write("agents/reviewer.yaml", &changed("from git")).push();
    world.agents.delete("reviewer").await.unwrap();
    assert_eq!(world.sync().await.conflicts.len(), 1);
    assert!(origin.show("agents/reviewer.yaml").is_ok());
    world.service.resolve(&admin(), "market", "agent:reviewer", Keep::Git).await.unwrap();
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("from git"));
}

#[tokio::test]
async fn the_same_change_on_both_sides_is_none() {
    let (origin, world) = in_step().await;
    origin.write("agents/reviewer.yaml", &changed("same")).push();
    world.put_agent("reviewer", "same", team_of(None)).await;
    let status = world.sync().await;
    assert_eq!((status.conflicts.len(), status.pending), (0, 0));
}

#[tokio::test]
async fn an_item_changed_while_git_was_read_is_kept() {
    let (origin, world) = in_step().await;
    origin.write("agents/reviewer.yaml", &changed("from git")).push();
    let meanwhile: Interfering = Box::new(|items| {
        items.get_mut("reviewer").unwrap().description = Some("a moment ago".into());
    });
    *world.agents.1.lock().unwrap() = Some(meanwhile);
    world.sync().await;
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("a moment ago"));
    assert_eq!(world.sync().await.conflicts.len(), 1);
}

type Interfering = Box<dyn FnOnce(&mut std::collections::BTreeMap<String, AgentDefinition>) + Send>;

#[tokio::test]
async fn an_item_of_the_same_id_on_both_sides_is_a_conflict_at_first() {
    let (origin, world) = (Origin::new(), World::new().await);
    origin.write("agents/reviewer.yaml", &changed("from git")).push();
    world.put_agent("reviewer", "from carrier", team_of(None)).await;
    let status = world.connect(&origin, takes("both")).await;
    assert_eq!(status.conflicts.len(), 1);
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("from carrier"));
}

#[tokio::test]
async fn a_broken_file_changes_nothing() {
    let (origin, world) = in_step().await;
    origin.text("agents/reviewer.yaml", "id: [").push();
    let status = world.sync().await;
    assert_eq!(status.problems.len(), 1);
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("reviews"));
    assert!(origin.show("agents/reviewer.yaml").unwrap().contains("id: ["));
}

#[tokio::test]
async fn many_deletions_in_git_wait_too() {
    let (origin, world) = (Origin::new(), World::new().await);
    for i in 0..11 {
        world.put_script(&format!("s{i:02}"), "x = 1", team_of(None)).await;
    }
    world.connect(&origin, takes("both")).await;
    git(&origin.work(), &["pull", "-q", "origin", "main"]).unwrap();
    std::fs::remove_dir_all(origin.work().join("scripts")).unwrap();
    origin.push();
    let status = world.sync().await;
    assert_eq!(status.held_deletions.in_carrier.len(), 11);
    assert!(world.script("s00").is_some());
    world.service.confirm_deletions(&admin(), "market", &status.held_deletions.in_carrier).await.unwrap();
    assert!(world.script("s00").is_none());
}

async fn switch(world: &World, settings: Value) {
    let mut body = json!({"id": "market", "name": "Market", "url": world.repos.0.lock().unwrap()["market"].url});
    body.as_object_mut().unwrap().extend(crate::testing::object(settings));
    world.service.change(&admin(), "market", RepoInput::parse(body).unwrap()).await.unwrap();
    world.sync().await;
}

#[tokio::test]
async fn a_synced_repository_can_be_switched_without_losing_anything() {
    let (origin, world) = (Origin::new(), World::new().await);
    origin.write("agents/r.json", &reviewer()).push();
    world.connect(&origin, json!({"visibility": "public", "trusted": true})).await;
    let before = origin.log();
    switch(&world, takes("both")).await;
    assert_eq!(origin.log(), before);
    assert_eq!(world.agent("reviewer").unwrap().source.unwrap().mode, "both");
    // Into the file it came from.
    world.put_agent("reviewer", "edited", team_of(None)).await;
    world.sync().await;
    assert!(origin.show("agents/r.json").unwrap().contains("edited"));

    switch(&world, takes("carrier")).await;
    assert_eq!(world.agent("reviewer").unwrap().source, None);
    assert!(origin.show("agents/r.json").unwrap().contains("visibility"));

    switch(&world, takes("git")).await;
    let source = world.agent("reviewer").unwrap().source.unwrap();
    assert_eq!((source.mode.as_str(), world.records.0.lock().unwrap().len()), ("read_only", 0));
    let status = world.sync().await;
    assert_eq!((status.state, status.problems), (SyncState::Ok, vec![]));
}

#[tokio::test]
async fn settings_name_the_source_of_truth_or_the_mode() {
    let mode = |body: Value| {
        let mut whole = json!({"id": "m", "name": "M", "url": "https://github.com/a/b", "visibility": "public"});
        whole.as_object_mut().unwrap().extend(crate::testing::object(body));
        RepoInput::parse(whole).unwrap().chosen_mode()
    };
    assert_eq!(mode(json!({})), RepoMode::ReadOnly);
    assert_eq!(mode(json!({"mode": "read_write"})), RepoMode::ReadWrite);
    assert_eq!(mode(json!({"source_of_truth": "both"})), RepoMode::Both);
    assert_eq!(mode(json!({"source_of_truth": "both", "mode": "read_write"})), RepoMode::ReadWrite);
    assert_eq!(mode(json!({"source_of_truth": "carrier", "mode": "read_only"})), RepoMode::Backup);
    assert_eq!(mode(json!({"source_of_truth": "git", "mode": "backup"})), RepoMode::ReadOnly);
    let world = World::new().await;
    for wrong in [json!({"visibility": "private"}), json!({"visibility": "public", "ref": "0".repeat(40)})] {
        let mut body = json!({"id": "m", "name": "M", "url": "https://github.com/a/b", "mode": "backup"});
        body.as_object_mut().unwrap().extend(crate::testing::object(wrong));
        assert!(world.service.add(&admin(), RepoInput::parse(body).unwrap()).await.is_err());
    }
}
