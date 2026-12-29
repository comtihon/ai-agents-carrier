//! Nobody was asked when the deployment configured the integration: its
//! workflows are there, switched off, until somebody sets them up.

use carrier_core::model::Owned;
use chrono::Utc;

use super::versions::{second, setups, NEEDS_SECOND};
use super::*;

const ALL: [&str; 3] = ["hub-watch", "hub-repair", "hub-nightly"];

fn started(world: World, scopes: HubScopes) -> Fixture {
    fixture_of(world, first(), SETUPS, scopes, true)
}

async fn deployed() -> Fixture {
    let hub = started(World::new(), HubScopes::Deployment);
    assert_eq!(hub.service.seed().await, ALL);
    hub
}

impl Fixture {
    /// Somebody saves the workflow.
    async fn saved(&self, id: &str, change: impl FnOnce(&mut WorkflowDefinition)) -> WorkflowDefinition {
        let stored = self.workflow(id).await.unwrap();
        let mut workflow = stored.clone();
        change(&mut workflow);
        workflow.stamp(Some(&stored), Utc::now());
        self.world.store.repository().put(&workflow).await.unwrap();
        self.workflow(id).await.unwrap()
    }

    /// `[installed, [awaits_setup of its workflows]]` of every setup.
    async fn standing(&self) -> Value {
        let row = |setup: &carrier_workflow::packs::setups::SetupView| {
            json!([setup.installed, setup.workflows.iter().map(|w| w.awaits_setup).collect::<Vec<_>>()])
        };
        self.view().await.setups.iter().map(row).collect::<Vec<_>>().into()
    }
}

fn outcomes(applied: &Applied) -> Value {
    applied.workflows.iter().map(|item| json!(item.outcome)).collect::<Vec<_>>().into()
}

#[tokio::test]
async fn the_workflows_are_created_once_and_switched_off() {
    let hub = deployed().await;
    for id in ALL {
        let workflow = hub.workflow(id).await.unwrap();
        assert!(!workflow.enabled && workflow.awaits_setup && workflow.ownership.owner_id.is_none(), "{id}");
        assert_eq!(workflow.integration.as_deref(), Some("hub"));
    }
    // An agent without an owner could be changed by everyone.
    assert!(hub.world.store.repository::<AgentDefinition>().list().await.unwrap().is_empty());
    assert!(hub.support.rules.lock().unwrap().is_empty() && hub.support.proposed.lock().unwrap().is_empty());
    let view = hub.view().await;
    assert!(view.suggested && view.setups[0].workflows[0].state == carrier_workflow::packs::DefaultState::Default);
    assert_eq!(hub.standing().await, json!([[false, [true]], [false, [true, true]], [false, [true]]]));

    hub.world.store.repository::<WorkflowDefinition>().delete("hub-watch").await.unwrap();
    let again = started(hub.world, HubScopes::Deployment);
    assert!(again.service.seed().await.is_empty());
    // Resetting keeps them waiting and brings nothing back.
    let reset = again.service.recreate(&admin(), "hub", None).await.unwrap();
    assert_eq!(json!(reset), json!({"recreated": ["hub-repair", "hub-nightly"], "created": []}));
    assert_eq!(again.standing().await[2], json!([false, [true]]));
}

#[tokio::test]
async fn where_somebody_is_asked_nothing_is_created() {
    for scopes in [HubScopes::Ui, HubScopes::Nowhere] {
        assert!(started(World::new(), scopes).service.seed().await.is_empty());
    }
}

#[tokio::test]
async fn a_setup_takes_over_what_nobody_touched() {
    let hub = deployed().await;
    let before = hub.workflow("hub-watch").await.unwrap();
    // Who would work there is shown for the one who asks: they will own it.
    hub.agent(json!({"id": "strict", "roles": ["reviewer"], "owner_id": "eve"})).await;
    assert_eq!(hub.view().await.setups[0].agents[0].agent_id.as_deref(), Some("strict"));

    let applied = hub.apply(&["watch"]).await.unwrap();
    assert_eq!((outcomes(&applied), &applied.rules), (json!(["updated"]), &vec!["watch".to_owned()]));
    assert_eq!(json!(applied.agents), json!([{"id": "hub-reviewer", "outcome": "created"}]));
    let watch = hub.workflow("hub-watch").await.unwrap();
    assert!(watch.enabled && !watch.awaits_setup && watch.created_at == before.created_at);
    assert_eq!(watch.ownership.owner_id.as_deref(), Some("eve"));
    assert_eq!(hub.standing().await, json!([[true, [false]], [false, [false, true]], [false, [true]]]));
    assert!(!hub.view().await.suggested);

    hub.nightly(json!({"schedule": "0 5 * * *"})).await.unwrap();
    let nightly = hub.workflow("hub-nightly").await.unwrap();
    assert_eq!((nightly.enabled, &nightly.steps[0].config["schedule"]), (true, &json!("0 5 * * *")));

    let copy = hub.service.duplicate(&admin(), "hub-repair", None).await.unwrap();
    assert!(!copy.awaits_setup);

    // From now on it is like any other.
    assert_eq!(outcomes(&hub.apply(&["watch"]).await.unwrap()), json!(["kept"]));
    hub.saved("hub-watch", |workflow| workflow.enabled = false).await;
    assert_eq!(outcomes(&hub.apply(&["watch"]).await.unwrap()), json!(["switched_off"]));
}

#[tokio::test]
async fn what_somebody_touched_stays_as_it_is() {
    let hub = deployed().await;
    hub.saved("hub-watch", |workflow| workflow.enabled = true).await;
    let off = hub.saved("hub-watch", |workflow| workflow.enabled = false).await;
    let edited = hub.saved("hub-repair", |workflow| workflow.description = "Mine".into()).await;
    let on = hub.saved("hub-nightly", |workflow| workflow.enabled = true).await;
    let applied = hub.apply(&["repair", "nightly"]).await.unwrap();
    assert_eq!(outcomes(&applied), json!(["switched_off", "switched_off", "kept"]));
    for (id, expected) in ALL.into_iter().zip([off, edited, on]) {
        assert_eq!(hub.workflow(id).await.unwrap(), expected);
    }
}

/// A file can be edited without carrier, which leaves the mark there.
#[tokio::test]
async fn a_mark_on_something_else_does_not_count() {
    let hub = deployed().await;
    let mut watch = hub.workflow("hub-watch").await.unwrap();
    watch.description = "Mine".into();
    hub.world.store.repository().put(&watch).await.unwrap();
    assert_eq!(outcomes(&hub.apply(&["watch"]).await.unwrap()), json!(["switched_off"]));
    assert_eq!(hub.workflow("hub-watch").await.unwrap().description, "Mine");
}

#[tokio::test]
async fn an_installation_with_setups_gets_only_what_is_missing() {
    let hub = started(World::new(), HubScopes::Deployment);
    hub.apply(&["watch"]).await.unwrap();
    let mine: WorkflowDefinition =
        serde_json::from_value(json!({"id": "hub-repair", "steps": [{"id": "a", "type": "work"}]})).unwrap();
    hub.world.store.repository().put(&mine).await.unwrap();
    let there = (hub.workflow("hub-watch").await, hub.workflow("hub-repair").await);
    assert_eq!(hub.service.seed().await, ["hub-nightly"]);
    assert_eq!((hub.workflow("hub-watch").await, hub.workflow("hub-repair").await), there);
    assert_eq!(*hub.support.rules.lock().unwrap(), ["watch"]);
}

#[tokio::test]
async fn one_that_waited_through_an_upgrade_is_set_up_as_it_is_shipped_now() {
    let first = Pack::embedded("hub", &[WATCH, REPAIR, super::versions::FIRST], &AGENTS).unwrap();
    let no_options = SETUPS.split("  options:").next().unwrap();
    let hub = fixture_of(World::new(), first, no_options, HubScopes::Deployment, true);
    assert_eq!(hub.service.seed().await, ALL);
    let hub = fixture_of(hub.world, second(), &setups(NEEDS_SECOND), HubScopes::Deployment, true);
    assert!(hub.service.seed().await.is_empty());
    assert_eq!(hub.standing().await[2], json!([false, [true]]));
    // What the earlier version had was nobody's choice.
    assert_eq!(hub.option("schedule").await, json!(["0 0 * * *", "0 0 * * *"]));
    assert_eq!(outcomes(&hub.nightly(json!({"schedule": "0 1 * * *"})).await.unwrap()), json!(["updated"]));
    let nightly = hub.workflow("hub-nightly").await.unwrap();
    assert_eq!((nightly.enabled, nightly.pack_version.as_deref(), nightly.steps.len()), (true, Some("2"), 2));
    assert_eq!(nightly.steps[0].config["schedule"], "0 1 * * *");
}
