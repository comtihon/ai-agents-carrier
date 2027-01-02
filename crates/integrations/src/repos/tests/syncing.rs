use carrier_agents::ports::KnownMachines;
use carrier_core::model::Visibility;
use carrier_core::ports::MaintenanceJob;

use super::super::parser::runner_id;
use super::*;

#[tokio::test]
async fn a_sync_creates_updates_and_prunes() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer()).write("workflows/review.yaml", &review());
    let commit = origin.push();
    let status = world.connect(&origin, json!({"visibility": "team", "team_id": "t1"})).await;
    assert_eq!((status.state, status.commit.as_deref()), (SyncState::Ok, Some(commit.as_str())));
    assert_eq!(json!(status.counts), json!({"agents": 1, "pools": 0, "runners": 0, "workflows": 1}));
    let agent = world.agent("reviewer").unwrap();
    assert_eq!((agent.ownership.visibility, agent.ownership.team_id.as_deref()), (Visibility::Team, Some("t1")));
    let source = agent.source.unwrap();
    assert_eq!((source.repo_id.as_str(), source.path.as_str()), ("market", "agents/reviewer.yaml"));
    assert!(agent.created_at.is_some());
    assert_eq!(world.followed(), ["saved review"]);

    // What belongs to this carrier survives.
    let mut workflow = world.workflow("review").unwrap();
    workflow.enabled = true;
    world.workflows.put(&workflow).await.unwrap();
    origin.write("workflows/review.yaml", &with(review(), "name", json!("Review v2")));
    let commit = origin.push();
    world.sync().await;
    let workflow = world.workflow("review").unwrap();
    assert_eq!((workflow.name.as_str(), workflow.enabled), ("Review v2", true));
    assert_eq!(world.followed(), ["saved review"]);
    // The untouched agent now comes from the new commit too.
    assert_eq!(world.agent("reviewer").unwrap().source.unwrap().commit, commit);

    origin.remove("agents/reviewer.yaml").remove("workflows/review.yaml").text("README.md", "empty");
    origin.push();
    world.sync().await;
    assert!(world.agent("reviewer").is_none() && world.workflow("review").is_none());
    assert_eq!(world.followed(), ["deleted agent reviewer", "deleted workflow review"]);
}

#[tokio::test]
async fn a_broken_file_keeps_the_last_good_item() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer()).push();
    world.connect(&origin, json!({"prune": false})).await;
    origin.text("agents/reviewer.yaml", "id: [broken").push();
    let status = world.sync().await;
    assert_eq!((status.problems.len(), status.counts["agents"]), (1, 0));
    assert!(world.agent("reviewer").unwrap().source.is_some());
    // Without pruning a removed file leaves an ordinary item.
    origin.remove("agents/reviewer.yaml").text("README.md", "empty").push();
    world.sync().await;
    assert_eq!(world.agent("reviewer").unwrap().source, None);
}

#[tokio::test]
async fn existing_items_are_never_taken_over() {
    let (world, origin) = (World::new().await, Origin::new());
    let mine = json!({"id": "reviewer", "name": "mine", "owner_id": "u1", "visibility": "private"});
    world.agents.put(&serde_json::from_value(mine).unwrap()).await.unwrap();
    origin.write("agents/reviewer.yaml", &reviewer()).push();
    let status = world.connect(&origin, json!({})).await;
    assert_eq!(status.problems[0].error, "agent 'reviewer' already exists (from carrier); not overwritten");
    assert_eq!(world.agent("reviewer").unwrap().name, "mine");
}

/// Each belongs to a user, who would work in a workflow of the repository.
#[tokio::test]
async fn the_ids_of_chat_work_are_not_for_repositories() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("workflows/work.yaml", &with(review(), "id", json!("chat-work-0011223344556677"))).push();
    let status = world.connect(&origin, json!({})).await;
    let error = &status.problems[0].error;
    assert!(error.starts_with("refused: The id 'chat-work-0011223344556677' is reserved"), "{error}");
    assert!(world.workflow("chat-work-0011223344556677").is_none());
}

#[tokio::test]
async fn the_ids_of_built_in_agents_are_not_for_repositories() {
    let (world, origin) = (World::new().await, Origin::new());
    let named = |name: &str| with(with(reviewer(), "id", json!("carrier-coder")), "name", json!(name));
    origin.write("agents/coder.yaml", &named("Ours")).push();
    let status = world.connect(&origin, json!({})).await;
    let error = &status.problems[0].error;
    assert!(error.starts_with("refused: The id 'carrier-coder' is reserved"), "{error}");
    assert!(world.agent("carrier-coder").is_none());

    // One it brought before goes on following its file.
    origin.write("agents/coder.yaml", &with(named("Ours"), "id", json!("coder"))).push();
    world.sync().await;
    let mut before = world.agent("coder").unwrap();
    before.id = "carrier-coder".into();
    world.agents.put(&before).await.unwrap();
    origin.write("agents/coder.yaml", &named("Newer")).push();
    let status = world.sync().await;
    assert!(status.problems.is_empty(), "{:?}", status.problems);
    assert_eq!(world.agent("carrier-coder").unwrap().name, "Newer");
}

#[tokio::test]
async fn workflows_may_use_each_other_in_any_order() {
    let (world, origin) = (World::new().await, Origin::new());
    let calls = |id: &str, other: &str| json!({"id": id, "name": id, "steps": [{"id": "s", "type": "llm", "workflow_id": other}]});
    origin.write("workflows/a.yaml", &calls("a", "b")).write("workflows/b.yaml", &calls("b", "review"));
    origin.write("workflows/review.yaml", &review()).write("workflows/z.yaml", &calls("z", "nowhere")).push();
    let status = world.connect(&origin, json!({})).await;
    assert!(world.workflow("a").is_some() && world.workflow("b").is_some() && world.workflow("z").is_none());
    let [problem] = status.problems.as_slice() else { panic!("{:?}", status.problems) };
    assert!(problem.path == "workflows/z.yaml" && problem.error.contains("refused: "), "{problem:?}");
}

#[tokio::test]
async fn items_use_only_what_is_as_visible_as_they_are() {
    let (world, origin) = (World::new().await, Origin::new());
    let mine = json!({"id": "secret", "name": "mine", "owner_id": "u1", "visibility": "private"});
    world.agents.put(&serde_json::from_value(mine.clone()).unwrap()).await.unwrap();
    let uses = json!({"id": "review", "name": "R", "steps": [{"id": "a", "type": "llm", "agent_id": "secret"}]});
    origin.write("workflows/review.yaml", &uses).push();
    let status = world.connect(&origin, json!({})).await;
    assert!(status.problems[0].error.contains("cannot use private agent 'secret'"), "{:?}", status.problems);
    assert!(world.workflow("review").is_none());
    // A grant to the workflow opens it.
    let grants = json!([{"id": "g", "grantee_type": "workflow", "grantee_id": "review"}]);
    world.agents.put(&serde_json::from_value(with(mine, "grants", grants)).unwrap()).await.unwrap();
    assert_eq!(world.sync().await.problems, []);
    assert!(world.workflow("review").is_some());
}

#[tokio::test]
async fn an_error_is_reported_and_the_items_stay() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer());
    let commit = origin.push();
    world.connect(&origin, json!({})).await;
    let settings = RepoInput::parse(json!({"url": origin.url, "ref": "nope"})).unwrap();
    world.service.change(&admin(), "market", settings).await.unwrap();
    let status = world.sync().await;
    assert_eq!((status.state, status.commit), (SyncState::Error, Some(commit)));
    assert!(status.error.unwrap().contains("git fetch failed"));
    assert!(world.agent("reviewer").is_some());
}

#[tokio::test]
async fn the_job_syncs_what_is_due_and_only_what_is_new() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer()).push();
    let job = SyncReposJob::new(Arc::clone(&world.service));
    assert_eq!(job.name(), "definition_repos.sync");
    world.connect(&origin, json!({})).await;
    assert_eq!(job.run(Object::new()).await.unwrap(), json!({"synced": [], "failed": {}}));

    let age = |hours: i64| {
        let mut repos = world.repos.0.lock().unwrap();
        let repo = repos.get_mut("market").unwrap();
        repo.status.synced_at = repo.status.synced_at.map(|at| at - chrono::Duration::hours(hours));
        repo.updated_at = repo.status.synced_at;
    };
    // The commit is applied already, so an item deleted here stays deleted.
    world.agents.delete("reviewer").await.unwrap();
    age(1);
    assert_eq!(job.run(Object::new()).await.unwrap(), json!({"synced": ["market"], "failed": {}}));
    assert!(world.agent("reviewer").is_none());
    // Changed settings are applied to the same commit.
    age(1);
    world.repos.0.lock().unwrap().get_mut("market").unwrap().updated_at = Some(chrono::Utc::now());
    job.run(Object::new()).await.unwrap();
    assert!(world.agent("reviewer").is_some());

    age(1);
    world.repos.0.lock().unwrap().get_mut("market").unwrap().git_ref = "nope".into();
    let result = job.run(Object::new()).await.unwrap();
    assert!(result["failed"]["market"].as_str().unwrap().contains("git fetch failed"), "{result}");
}

#[tokio::test]
async fn one_sync_at_a_time() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer()).push();
    let settings = RepoInput::parse(json!({"id": "market", "url": origin.url})).unwrap();
    world.service.add(&admin(), settings).await.unwrap();
    let lock = world.service.lock("market").await.unwrap().unwrap();
    assert_eq!(world.sync().await.state, SyncState::Never);
    world.service.unlock(lock).await;
    assert_eq!(world.sync().await.state, SyncState::Ok);
}

#[tokio::test]
async fn a_listed_machine_is_known_until_its_file_is_removed() {
    let (world, origin) = (World::new().await, Origin::new());
    let (jwk, thumbprint) = device();
    let machine =
        json!({"name": "dc1", "device_key": jwk, "labels": {"site": "dc"}, "agent_concurrency": {"claude": 2}});
    origin.write("runners/dc1.yaml", &machine);
    origin.write("agents/on-dc1.yaml", &json!({"id": "on-dc1", "runner": "dc1", "acp_agent": "claude"}));
    origin.write("pools/p.yaml", &json!({"id": "p", "members": ["on-dc1"]})).push();
    let status = world.connect(&origin, json!({"trusted": true, "visibility": "team", "team_id": "t1"})).await;
    assert_eq!(status.problems, []);
    let stable = runner_id("market", "dc1");
    assert_eq!(world.agent("on-dc1").unwrap().runner_id.as_ref(), Some(&stable));
    assert_eq!(world.pools.get("p").await.unwrap().unwrap().members[0].added_by.as_deref(), Some("repo:market"));

    let known = KnownMachines::find(&*world.service, &thumbprint).await.unwrap().unwrap();
    assert_eq!((&known.id, known.name.as_str()), (&stable, "dc1"));
    assert_eq!((known.agent_concurrency["claude"], known.labels["site"].as_str()), (2, "dc"));
    assert_eq!((known.ownership.visibility, known.ownership.team_id.as_deref()), (Visibility::Team, Some("t1")));
    assert_eq!(known.approved_by.as_deref(), Some("repo:market"));
    assert_eq!(known.approved_by_name.as_deref(), Some("repository Market"));
    assert!(known.proxy_auto_update);
    assert!(KnownMachines::find(&*world.service, "another").await.unwrap().is_none());

    world.runners.put(&known).await.unwrap();
    origin.remove("runners/dc1.yaml").remove("agents/on-dc1.yaml").remove("pools/p.yaml");
    origin.text("README.md", "empty").push();
    world.followed();
    world.sync().await;
    assert!(world.runners.get(&stable).await.unwrap().is_none());
    assert_eq!(
        world.followed(),
        ["deleted agent on-dc1", "deleted runtime pool p", format!("deleted runner {stable}").as_str()]
    );
    assert!(KnownMachines::find(&*world.service, &thumbprint).await.unwrap().is_none());
}

#[tokio::test]
async fn machines_of_an_untrusted_or_disabled_repository_are_not_known() {
    let (world, origin) = (World::new().await, Origin::new());
    let (jwk, thumbprint) = device();
    origin.write("runners/dc1.yaml", &json!({"name": "dc1", "device_key": jwk})).push();
    world.connect(&origin, json!({"trusted": true})).await;
    assert!(KnownMachines::find(&*world.service, &thumbprint).await.unwrap().is_some());
    for settings in [json!({"trusted": false}), json!({"trusted": true, "enabled": false})] {
        let body = with(settings, "url", json!(origin.url));
        world.service.change(&admin(), "market", RepoInput::parse(body).unwrap()).await.unwrap();
        assert!(KnownMachines::find(&*world.service, &thumbprint).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn a_connected_machine_is_adopted_unless_it_is_someone_elses() {
    let (world, origin) = (World::new().await, Origin::new());
    let ((ours, our_key), (theirs, their_key)) = (device(), device());
    for (id, key, owner, name) in
        [("rnr-existing", &our_key, "u-admin", "Ada"), ("rnr-someone", &their_key, "u-2", "Other")]
    {
        let runner = json!({"id": id, "name": "old", "device_key_thumbprint": key, "owner_id": owner,
                            "owner_name": name, "visibility": "private"});
        world.runners.put(&serde_json::from_value(runner).unwrap()).await.unwrap();
    }
    origin.write("runners/theirs.yaml", &json!({"name": "theirs", "device_key": theirs}));
    origin.write("runners/dc1.yaml", &json!({"name": "dc1", "device_key": ours}));
    origin.write("agents/on-dc1.yaml", &json!({"id": "on-dc1", "runner": "dc1"})).push();
    let status = world.connect(&origin, json!({"trusted": true})).await;

    let runner = world.runners.get("rnr-existing").await.unwrap().unwrap();
    assert_eq!((runner.name.as_str(), runner.ownership.visibility), ("dc1", Visibility::Public));
    assert_eq!(runner.source.unwrap().repo_id, "market");
    assert_eq!(world.agent("on-dc1").unwrap().runner_id.as_deref(), Some("rnr-existing"));
    let other = world.runners.get("rnr-someone").await.unwrap().unwrap();
    assert_eq!((other.name.as_str(), other.ownership.visibility, other.source), ("old", Visibility::Private, None));
    assert!(status.problems[0].error.contains("already enrolled by Other"), "{:?}", status.problems);
    assert!(KnownMachines::find(&*world.service, &their_key).await.unwrap().is_none());
}

/// Somebody shares the agent with Eve and limits it while the sync is about to
/// write its own version.
fn interfere(world: &World) {
    let change = |agents: &mut std::collections::BTreeMap<String, AgentDefinition>| {
        let agent = agents.get_mut("reviewer").unwrap();
        let grants = json!([{"id": "g1", "grantee_type": "user", "grantee_id": "u-eve", "access": "read"}]);
        agent.ownership.grants = serde_json::from_value(grants).unwrap();
        agent.max_concurrency = Some(7);
    };
    *world.agents.1.lock().unwrap() = Some(Box::new(change));
}

#[tokio::test]
async fn a_sync_keeps_what_is_saved_at_the_same_moment() {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer()).push();
    world.connect(&origin, json!({"prune": false})).await;
    let kept = |world: &World| {
        let agent = world.agent("reviewer").unwrap();
        assert!(world.agents.1.lock().unwrap().is_none(), "nobody interfered");
        assert_eq!((agent.ownership.grants.len(), agent.max_concurrency), (1, Some(7)));
        // For the next case.
        let mut undone = AgentDefinition { max_concurrency: None, ..agent.clone() };
        undone.ownership.grants.clear();
        world.agents.0.lock().unwrap().insert("reviewer".into(), undone);
        agent
    };

    // The file changed.
    let commit = origin.write("agents/reviewer.yaml", &with(reviewer(), "name", json!("Renamed"))).push();
    interfere(&world);
    world.sync().await;
    let agent = kept(&world);
    assert_eq!((agent.name.as_str(), agent.source.unwrap().commit), ("Renamed", commit));

    // Only another file did.
    let commit = origin.write("workflows/review.yaml", &review()).push();
    interfere(&world);
    world.sync().await;
    assert_eq!(kept(&world).source.unwrap().commit, commit);

    // Its file is gone, and the repository leaves such items behind.
    origin.remove("agents/reviewer.yaml").push();
    interfere(&world);
    world.sync().await;
    assert_eq!(kept(&world).source, None);
}

/// Who approves is said by the repository; how many runs go at once by this
/// carrier.
#[tokio::test]
async fn a_sync_brings_the_approvers_and_keeps_the_limit() {
    let (world, origin) = (World::new().await, Origin::new());
    let named = |names: Value| with(review(), "approvers", names);
    origin.write("workflows/review.yaml", &named(json!(["ann"]))).push();
    world.connect(&origin, json!({})).await;
    let first = world.workflow("review").unwrap();
    assert_eq!((&first.approvers, first.max_concurrency), (&vec!["ann".to_owned()], None));

    let limited = WorkflowDefinition { max_concurrency: Some(2), ..first };
    world.workflows.0.lock().unwrap().insert("review".into(), limited);
    let file = with(named(json!(["ann", "bob"])), "max_concurrency", json!(9));
    origin.write("workflows/review.yaml", &file).push();
    world.sync().await;
    let synced = world.workflow("review").unwrap();
    assert_eq!((synced.approvers.len(), synced.max_concurrency), (2, Some(2)));

    origin.write("workflows/review.yaml", &review()).push();
    world.sync().await;
    assert!(world.workflow("review").unwrap().approvers.is_empty());
}
