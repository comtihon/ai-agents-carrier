//! Carrier → git.

use carrier_core::model::{ItemSource, Ownership, Visibility};

use super::*;

pub(super) fn team_of(team: Option<&str>) -> Ownership {
    Ownership {
        visibility: if team.is_some() { Visibility::Team } else { Visibility::Public },
        team_id: team.map(str::to_owned),
        owner_id: Some("u-owner".into()),
        ..Ownership::default()
    }
}

fn private() -> Ownership {
    Ownership { visibility: Visibility::Private, ..team_of(None) }
}

impl World {
    pub(super) async fn put_agent(&self, id: &str, text: &str, ownership: Ownership) {
        let agent = with(with(reviewer(), "id", json!(id)), "description", json!(text));
        let mut agent: AgentDefinition = serde_json::from_value(agent).unwrap();
        agent.ownership = ownership;
        agent.source = self.agent(id).and_then(|stored| stored.source);
        self.agents.put(&agent).await.unwrap();
    }

    pub(super) async fn put_script(&self, id: &str, code: &str, ownership: Ownership) {
        let script = json!({"id": id, "name": id, "code": code});
        let mut script: ScriptDefinition = serde_json::from_value(script).unwrap();
        script.ownership = ownership;
        script.source = self.script(id).and_then(|stored| stored.source);
        self.scripts.put(&script).await.unwrap();
    }

    pub(super) async fn put_workflow(&self, id: &str, enabled: bool) {
        let mut workflow: WorkflowDefinition = serde_json::from_value(with(review(), "id", json!(id))).unwrap();
        workflow.ownership = team_of(None);
        workflow.enabled = enabled;
        self.workflows.put(&workflow).await.unwrap();
    }

    pub(super) fn script(&self, id: &str) -> Option<ScriptDefinition> {
        self.scripts.0.lock().unwrap().get(id).cloned()
    }

    pub(super) async fn state(&self, caller: &Caller, kind: &str, id: &str) -> Option<ItemBackup> {
        self.service.backup_state(caller, None).await.unwrap().items[kind].get(id).cloned()
    }

    async fn note(&self, caller: &Caller, kind: ResourceKind, id: &str) {
        let ownership = team_of(None);
        self.service.note(caller, kind, id, Some(&ownership)).await.unwrap();
    }
}

pub(super) fn takes(truth: &str) -> Value {
    json!({"source_of_truth": truth, "visibility": "public", "trusted": true})
}

/// `git` cannot be reached: the repository is somewhere else for a while.
fn away(origin: &Origin) {
    std::fs::rename(origin.dir.path().join("origin.git"), origin.dir.path().join("gone.git")).unwrap();
}

fn back(origin: &Origin) {
    std::fs::rename(origin.dir.path().join("gone.git"), origin.dir.path().join("origin.git")).unwrap();
}

#[tokio::test]
async fn a_backup_fills_an_empty_repository() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    world.put_agent("ours", "of a team", team_of(Some("t1"))).await;
    world.put_agent("mine", "private", private()).await;
    world.put_script("tidy", "print('hi')\n", team_of(None)).await;
    world.put_workflow("review", true).await;
    let status = world.connect(&origin, takes("carrier")).await;
    assert_eq!((status.state, status.error, status.pending), (SyncState::Ok, None, 0));
    assert_eq!(status.counts, [("agents".into(), 2), ("scripts".into(), 1), ("workflows".into(), 1)].into());

    assert!(origin.show("agents/reviewer.yaml").unwrap().contains("visibility: public"));
    let ours = origin.show("agents/ours.yaml").unwrap();
    assert!(ours.contains("team_id: t1") && !ours.contains("u-owner"), "{ours}");
    assert!(origin.show("scripts/tidy.yaml").unwrap().contains("print('hi')"));
    assert!(origin.show("workflows/review.yaml").unwrap().contains("enabled: true"));
    // Nobody hears of a private item, not even by its name.
    assert!(origin.show("agents/mine.yaml").is_err());
    assert!(!origin.log().contains("mine"), "{}", origin.log());
    // Items stay carrier's own.
    assert_eq!(world.agent("reviewer").unwrap().source, None);

    let state = world.state(&admin(), "agent", "reviewer").await.unwrap();
    assert_eq!((state.state, state.repo_id.as_deref()), (BackupState::BackedUp, Some("market")));
    assert_eq!(state.path.as_deref(), Some("agents/reviewer.yaml"));
}

#[tokio::test]
async fn nothing_changed_means_no_commit() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    let first = world.connect(&origin, takes("carrier")).await;
    assert_eq!(world.sync().await.commit, first.commit);
    assert_eq!(origin.log().lines().filter(|line| line.contains("carrier:")).count(), 1);
}

#[tokio::test]
async fn commits_carry_the_name_of_whoever_changed_the_item() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.connect(&origin, takes("carrier")).await;
    let (ada, bob) = (admin(), user("u-bob", "Bob\nB", false));
    world.put_agent("a", "one", team_of(None)).await;
    world.put_agent("b", "two", team_of(None)).await;
    world.put_script("c", "x = 1", team_of(None)).await;
    world.note(&ada, ResourceKind::Agent, "a").await;
    world.note(&bob, ResourceKind::Agent, "b").await;
    world.note(&bob, ResourceKind::Script, "c").await;
    world.sync().await;
    let log = origin.log();
    assert!(log.contains("Ada Admin|carrier@example.invalid|carrier|carrier: add agent a|"), "{log}");
    assert!(log.contains("Bob B|carrier@example.invalid|carrier|carrier: change 2 items|add agent b"), "{log}");
    assert!(log.contains("Changed in carrier by Bob B.") && log.contains("Carrier-User: u-bob"), "{log}");
    assert!(world.changes.0.lock().unwrap().is_empty());

    // A deletion is a commit as well.
    world.agents.delete("a").await.unwrap();
    world.service.note(&ada, ResourceKind::Agent, "a", None).await.unwrap();
    world.sync().await;
    assert!(origin.show("agents/a.yaml").is_err());
    assert!(origin.log().contains("Ada Admin|carrier@example.invalid|carrier|carrier: delete agent a|"));
}

#[tokio::test]
async fn git_being_away_leaves_the_change_pending() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    world.connect(&origin, takes("both")).await;
    away(&origin);
    // Saving asks nobody.
    let stored = world.agent("reviewer").unwrap();
    let mut new = AgentDefinition { description: Some("better".into()), ..stored.clone() };
    assert!(!world.service.before_save(&admin(), &stored, &mut new, None).await.unwrap());
    world.agents.put(&new).await.unwrap();
    world.note(&admin(), ResourceKind::Agent, "reviewer").await;

    let status = world.sync().await;
    assert_eq!((status.state, status.pending), (SyncState::Error, 1));
    assert_eq!(world.state(&admin(), "agent", "reviewer").await.unwrap().state, BackupState::Pending);
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("better"));

    // Due again although its interval has not passed.
    back(&origin);
    assert_eq!(world.service.sync_due().await.unwrap()["synced"], json!(["market"]));
    assert!(origin.show("agents/reviewer.yaml").unwrap().contains("better"));
    assert!(origin.log().contains("Ada Admin|"));
    assert_eq!(world.state(&admin(), "agent", "reviewer").await.unwrap().state, BackupState::BackedUp);
    assert_eq!(world.service.sync_due().await.unwrap()["synced"], json!([]));
}

#[tokio::test]
async fn a_change_nobody_told_about_is_found() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.connect(&origin, takes("carrier")).await;
    world.put_script("captured", "x = 1", team_of(None)).await;
    assert_eq!(world.sync().await.pending, 0);
    assert!(origin.show("scripts/captured.yaml").is_ok());
    assert!(origin.log().contains("carrier|carrier@example.invalid|carrier|carrier: add script captured|"));
}

#[tokio::test]
async fn a_backup_replaces_what_was_changed_in_git_and_says_so() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    world.connect(&origin, takes("carrier")).await;
    git(&origin.work(), &["pull", "-q", "origin", "main"]).unwrap();
    origin.write("agents/reviewer.yaml", &with(reviewer(), "description", json!("hacked")));
    origin.write("agents/other.yaml", &with(reviewer(), "id", json!("other"))).text("README.md", "mine").push();
    let status = world.sync().await;
    assert_eq!(status.warnings.len(), 1);
    assert_eq!(status.warnings[0].path, "agents/reviewer.yaml");
    assert!(origin.show("agents/reviewer.yaml").unwrap().contains("reviews"));
    assert_eq!(world.agent("reviewer").unwrap().description.as_deref(), Some("reviews"));
    // Not carrier's, so neither taken nor removed.
    assert!(world.agent("other").is_none());
    assert!(origin.show("agents/other.yaml").is_ok() && origin.show("README.md").is_ok());
}

#[tokio::test]
async fn many_deletions_wait_for_an_administrator() {
    let (origin, world) = (Origin::new(), World::new().await);
    for i in 0..12 {
        world.put_script(&format!("s{i:02}"), "x = 1", team_of(None)).await;
    }
    world.connect(&origin, takes("carrier")).await;
    world.scripts.0.lock().unwrap().clear();
    world.put_script("new", "x = 1", team_of(None)).await;
    let status = world.sync().await;
    assert_eq!(status.held_deletions.in_git.len(), 12);
    assert!(origin.show("scripts/s00.yaml").is_ok());
    // Everything else goes on.
    assert!(origin.show("scripts/new.yaml").is_ok());

    let service = &world.service;
    let nobody = user("u", "U", false);
    let shown = status.held_deletions.in_git;
    assert!(service.confirm_deletions(&nobody, "market", &shown).await.is_err());
    assert!(service.confirm_deletions(&admin(), "market", &["script:nope".into()]).await.is_err());
    let view = service.confirm_deletions(&admin(), "market", &shown).await.unwrap();
    assert_eq!(view.status.held_deletions, HeldDeletions::default());
    assert!(origin.show("scripts/s00.yaml").is_err());
    assert!(world.repos.0.lock().unwrap()["market"].confirmed_deletions.is_empty());
}

#[tokio::test]
async fn ten_deletions_do_not_wait() {
    let (origin, world) = (Origin::new(), World::new().await);
    for i in 0..10 {
        world.put_script(&format!("s{i}"), "x = 1", team_of(None)).await;
    }
    world.connect(&origin, takes("carrier")).await;
    world.scripts.0.lock().unwrap().clear();
    assert_eq!(world.sync().await.held_deletions, HeldDeletions::default());
    assert!(origin.show("scripts/s0.yaml").is_err());
}

#[tokio::test]
async fn an_item_with_a_credential_stays_in_carrier() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_script("tidy", "x = 1\n", team_of(None)).await;
    world.connect(&origin, takes("carrier")).await;
    let credential = ["hunter2", "Xk9"].concat();
    world.put_script("tidy", &format!("import os\npassword = '{credential}'\n"), team_of(None)).await;
    let status = world.sync().await;
    assert_eq!(status.blocked.len(), 1);
    assert!(status.blocked[0].reason.contains("code, line 2"), "{:?}", status.blocked);
    let told = serde_json::to_string(&status).unwrap();
    assert!(!told.contains(&credential) && !origin.show("scripts/tidy.yaml").unwrap().contains(&credential));
    let state = world.state(&admin(), "script", "tidy").await.unwrap();
    assert_eq!(state.state, BackupState::Failed);

    // Once it is gone the item is exported again.
    world.put_script("tidy", "import os\npassword = os.environ['PASSWORD']\n", team_of(None)).await;
    assert_eq!(world.state(&admin(), "script", "tidy").await.unwrap().state, BackupState::Pending);
    assert!(world.sync().await.blocked.is_empty());
    assert!(origin.show("scripts/tidy.yaml").unwrap().contains("os.environ"));
}

#[tokio::test]
async fn an_item_that_became_private_leaves_git_but_not_carrier() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    world.connect(&origin, takes("both")).await;
    assert!(world.agent("reviewer").unwrap().source.is_some());
    world.put_agent("reviewer", "reviews", private()).await;
    world.sync().await;
    assert!(origin.show("agents/reviewer.yaml").is_err());
    assert_eq!(world.agent("reviewer").unwrap().source, None);
    let state = world.state(&admin(), "agent", "reviewer").await.unwrap();
    assert_eq!((state.state, state.reason.as_deref()), (BackupState::CarrierOnly, Some("private")));
}

#[tokio::test]
async fn a_team_repository_takes_only_what_is_the_teams() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("ours", "", team_of(Some("t1"))).await;
    world.put_agent("theirs", "", team_of(Some("t2"))).await;
    world.put_agent("everybodys", "", team_of(None)).await;
    let settings = json!({"source_of_truth": "carrier", "visibility": "team", "team_id": "t1"});
    world.connect(&origin, settings).await;
    assert!(origin.show("agents/ours.yaml").is_ok());
    assert!(origin.show("agents/theirs.yaml").is_err() && origin.show("agents/everybodys.yaml").is_err());
    let state = world.state(&admin(), "agent", "theirs").await.unwrap();
    assert_eq!(state.reason.as_deref(), Some("no_repository"));
}

#[tokio::test]
async fn what_comes_with_carrier_or_from_another_repository_is_not_exported() {
    let (origin, world) = (Origin::new(), World::new().await);
    let mut shipped: WorkflowDefinition = serde_json::from_value(review()).unwrap();
    (shipped.ownership, shipped.readonly) = (team_of(None), true);
    world.workflows.put(&shipped).await.unwrap();
    let elsewhere = Origin::new();
    elsewhere.write("agents/r.yaml", &reviewer()).push();
    let body = json!({"id": "first", "name": "First", "url": elsewhere.url, "visibility": "public"});
    world.service.add(&admin(), RepoInput::parse(body).unwrap()).await.unwrap();
    world.service.sync("first", true).await.unwrap();
    world.connect(&origin, takes("carrier")).await;
    assert!(origin.show("workflows/review.yaml").is_err() && origin.show("agents/reviewer.yaml").is_err());
    assert_eq!(world.state(&admin(), "workflow", "review").await.unwrap().reason.as_deref(), Some("shipped"));
    let synced = world.state(&admin(), "agent", "reviewer").await.unwrap();
    assert_eq!((synced.state, synced.repo_id.as_deref()), (BackupState::BackedUp, Some("first")));
}

#[tokio::test]
async fn the_state_shows_only_what_the_caller_sees() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("ours", "", team_of(Some("t1"))).await;
    world.put_agent("everybodys", "", team_of(None)).await;
    world.connect(&origin, takes("carrier")).await;
    let stranger = user("u-x", "X", false);
    assert!(world.state(&stranger, "agent", "ours").await.is_none());
    assert!(world.state(&stranger, "agent", "everybodys").await.is_some());
    let only = world.service.backup_state(&stranger, Some("script")).await.unwrap();
    assert_eq!(only.items.keys().collect::<Vec<_>>(), [&"script"]);
}

#[tokio::test]
async fn deleting_the_repository_keeps_the_items() {
    for truth in ["carrier", "both"] {
        let (origin, world) = (Origin::new(), World::new().await);
        world.put_agent("reviewer", "reviews", team_of(None)).await;
        world.connect(&origin, takes(truth)).await;
        world.service.delete(&admin(), "market", false).await.unwrap();
        assert_eq!(world.agent("reviewer").unwrap().source, None::<ItemSource>);
        assert!(world.records.0.lock().unwrap().is_empty());
        assert!(origin.show("agents/reviewer.yaml").is_ok());
    }
}

#[tokio::test]
async fn an_item_that_cannot_be_read_is_not_a_deletion() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(None)).await;
    world.connect(&origin, takes("carrier")).await;
    // It is there, only the list does not show it.
    world.agents.hide("reviewer");
    world.sync().await;
    assert!(origin.show("agents/reviewer.yaml").is_ok());
}

#[tokio::test]
async fn restores_from_a_backup_on_demand_only() {
    let (origin, world) = (Origin::new(), World::new().await);
    world.put_agent("reviewer", "reviews", team_of(Some("t1"))).await;
    world.put_agent("carrier-coder", "from before the id was reserved", team_of(None)).await;
    world.put_script("tidy", "x = 1\n", team_of(None)).await;
    world.put_workflow("review", true).await;
    world.connect(&origin, takes("carrier")).await;
    // Another carrier with the same repository.
    let world = World::new().await;
    world.put_script("tidy", "x = 2\n", private()).await;
    world.connect(&origin, takes("carrier")).await;
    assert!(world.agent("reviewer").is_none());

    let service = &world.service;
    assert!(service.restore_preview(&user("u", "U", false), "market").await.is_err());
    let preview = service.restore_preview(&admin(), "market").await.unwrap();
    let action = |id: &str| preview.items.iter().find(|item| item.id == id).unwrap().action;
    assert_eq!(action("reviewer"), RestoreAction::Create);
    assert_eq!(action("carrier-coder"), RestoreAction::Blocked);
    assert_eq!(action("tidy"), RestoreAction::Replace);
    let request = |commit: &str, items: &[&str]| RestoreRequest {
        commit: commit.into(),
        items: items.iter().map(|&item| item.into()).collect(),
        enable_workflows: false,
    };
    let old = service.restore(&admin(), "market", &request("0123", &["agent:reviewer"])).await;
    assert!(matches!(old, Err(carrier_core::Error::Conflict(_))));
    let all = request(&preview.commit, &["agent:reviewer", "script:tidy", "workflow:review", "agent:nope"]);
    let restored = service.restore(&admin(), "market", &all).await.unwrap();
    assert_eq!(restored.restored, ["agent:reviewer", "script:tidy", "workflow:review"]);
    assert_eq!(restored.failed, []);
    let agent = world.agent("reviewer").unwrap();
    assert_eq!((agent.ownership.visibility, agent.ownership.team_id.as_deref()), (Visibility::Team, Some("t1")));
    assert_eq!(agent.ownership.owner_id.as_deref(), Some("u-admin"));
    // Whose it is and who sees it stays.
    let script = world.script("tidy").unwrap();
    assert_eq!((script.code.as_str(), script.ownership.visibility), ("x = 1\n", Visibility::Private));
    assert!(!world.workflow("review").unwrap().enabled);
}
