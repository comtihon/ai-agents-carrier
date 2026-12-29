use carrier_core::Error;

use super::super::document::render;
use super::*;

async fn synced(settings: Value) -> (World, Origin) {
    let (world, origin) = (World::new().await, Origin::new());
    origin.write("agents/reviewer.yaml", &reviewer()).write("workflows/review.yaml", &review()).push();
    assert_eq!(world.connect(&origin, settings).await.problems, []);
    (world, origin)
}

fn renamed(agent: &AgentDefinition) -> AgentDefinition {
    AgentDefinition { name: "Changed in carrier".into(), ..agent.clone() }
}

#[tokio::test]
async fn read_only_items_refuse_edits_but_not_local_changes() {
    let (world, _origin) = synced(json!({})).await;
    let caller = user("u-ada", "Ada", false);
    let existing = world.agent("reviewer").unwrap();
    let error = world.service.before_save(&caller, &existing, &mut renamed(&existing), None).await.unwrap_err();
    let expected = "agent 'reviewer' is managed by repository 'Market' (read-only): duplicate it to customise it";
    assert_eq!(error, Error::Forbidden(expected.into()));
    let deleted = world.service.before_delete(&caller, &existing).await;
    assert!(matches!(deleted, Err(Error::Forbidden(_))));

    let mut limited = AgentDefinition { max_concurrency: Some(3), source: None, ..existing.clone() };
    world.service.before_save(&caller, &existing, &mut limited, None).await.unwrap();
    assert_eq!(limited.source, existing.source);
    let workflow = world.workflow("review").unwrap();
    let mut on = WorkflowDefinition { enabled: true, max_concurrency: Some(1), ..workflow.clone() };
    world.service.before_save(&caller, &workflow, &mut on, None).await.unwrap();

    let private = Some(carrier_core::model::Visibility::Private);
    let shared = world.service.before_save(&caller, &existing, &mut limited, private).await;
    assert!(shared.unwrap_err().to_string().contains("gets its visibility from repository 'Market'"));
}

#[tokio::test]
async fn an_edit_of_a_read_write_item_is_pushed() {
    let (world, origin) = synced(json!({"mode": "read_write"})).await;
    let existing = world.agent("reviewer").unwrap();
    let mut changed = renamed(&existing);
    changed.ownership.owner_id = Some("mallory".into());
    let caller = user("u-ada", "Ada Admin", false);
    world.service.before_save(&caller, &existing, &mut changed, None).await.unwrap();
    assert_eq!(changed.ownership, existing.ownership);
    let log = origin.log();
    assert!(log.starts_with("Ada Admin|carrier@example.invalid|carrier|carrier: update agent reviewer|"), "{log}");
    assert!(log.contains("Carrier-User: u-ada") && !log.contains("ada@example.com"), "{log}");
    let file = origin.show("agents/reviewer.yaml").unwrap();
    assert!(file.contains("Changed in carrier") && !file.contains("owner_id") && !file.contains("source"), "{file}");
    // The other files are still there.
    assert!(origin.show("workflows/review.yaml").is_ok());

    // The next sync finds what is stored already.
    world.agents.put(&changed).await.unwrap();
    let status = world.sync().await;
    assert_eq!(status.commit, changed.source.as_ref().map(|s| s.commit.clone()));
    assert_eq!(world.agent("reviewer"), Some(changed));
}

#[tokio::test]
async fn an_edit_of_a_stale_file_conflicts() {
    let (world, origin) = synced(json!({"mode": "read_write"})).await;
    origin.write("agents/reviewer.yaml", &with(reviewer(), "name", json!("Changed in git"))).push();
    let existing = world.agent("reviewer").unwrap();
    let error = world.service.before_save(&admin(), &existing, &mut renamed(&existing), None).await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("changed in git since the last sync")), "{error}");
    assert!(origin.show("agents/reviewer.yaml").unwrap().contains("Changed in git"));
}

#[tokio::test]
async fn an_edit_waits_for_no_sync() {
    let (world, _origin) = synced(json!({"mode": "read_write"})).await;
    let _lock = world.service.lock("market").await.unwrap().unwrap();
    let existing = world.agent("reviewer").unwrap();
    let error = world.service.before_delete(&admin(), &existing).await.unwrap_err();
    assert_eq!(error, Error::Conflict("repository 'Market' is syncing; try again in a moment".into()));
}

#[tokio::test]
async fn deleting_a_read_write_item_removes_its_file() {
    let (world, origin) = synced(json!({"mode": "read_write"})).await;
    world.service.before_delete(&admin(), &world.workflow("review").unwrap()).await.unwrap();
    assert!(origin.show("workflows/review.yaml").is_err());
    assert!(origin.show("agents/reviewer.yaml").is_ok());
}

#[tokio::test]
async fn items_without_a_repository_are_ordinary() {
    let (world, _origin) = synced(json!({})).await;
    let existing = world.agent("reviewer").unwrap();
    world.repos.delete("market").await.unwrap();
    let mut changed = renamed(&existing);
    world.service.before_save(&admin(), &existing, &mut changed, None).await.unwrap();
    assert_eq!(changed.source, None);
    world.service.before_delete(&admin(), &existing).await.unwrap();
}

#[test]
fn runners_are_changed_in_git_only() {
    let runner = |source: Value| serde_json::from_value::<Runner>(json!({"id": "rnr-1", "source": source})).unwrap();
    let error = refuse_managed(&runner(json!({"repo_id": "r", "repo_name": "R"}))).unwrap_err();
    assert_eq!(error, Error::Forbidden("runner 'rnr-1' is managed by repository 'R': change it in git".into()));
    refuse_managed(&runner(Value::Null)).unwrap();
}

#[test]
fn a_file_holds_only_what_differs_from_the_defaults() {
    let workflow = json!({
        "id": "w", "name": "W", "enabled": true, "visibility": "team", "team_id": "t1",
        "steps": [{"id": "a", "type": "python", "code": "1", "script_id": "w-a"},
                  {"id": "b", "type": "python", "script_id": "library"}],
    });
    let workflow: WorkflowDefinition = serde_json::from_value(workflow).unwrap();
    let written: Value = serde_json::from_slice(&render(&workflow, "workflows/w.json").unwrap()).unwrap();
    let fields: Vec<_> = written.as_object().unwrap().keys().collect();
    assert_eq!(fields, ["id", "name", "steps"]);
    assert_eq!(written["steps"][0].get("script_id"), None);
    assert_eq!(written["steps"][1]["script_id"], "library");
    let yaml = String::from_utf8(render(&workflow, "workflows/w.yaml").unwrap()).unwrap();
    assert!(yaml.starts_with("id: w\nname: W\nsteps:\n"), "{yaml}");
}

#[tokio::test]
async fn only_who_may_change_an_item_can_push_a_change() {
    let (world, origin) = synced(json!({"mode": "read_write"})).await;
    let mut existing = world.agent("reviewer").unwrap();
    existing.ownership.owner_id = Some("u-admin".into());
    let before = origin.log();
    let eve = user("u-eve", "Eve", false);
    let saved = world.service.before_save(&eve, &existing, &mut renamed(&existing), None).await;
    let deleted = world.service.before_delete(&eve, &existing).await;
    for (refused, verb) in [(saved.map(drop), "change"), (deleted, "delete")] {
        let expected = format!("Only the owner of agent 'reviewer' (or a super admin) may {verb} it");
        assert_eq!(refused, Err(Error::Forbidden(expected)));
    }
    assert_eq!(origin.log(), before);
}
