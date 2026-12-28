//! An installed workflow that is older than what a setup needs.

use super::*;

/// As it was shipped first: without the step that sweeps.
pub(super) const FIRST: &str = r#"
default_key: nightly
pack_version: 1
enabled: true
steps:
  - {id: clock, type: cron, schedule: "0 1 * * *", timezone: UTC}
"#;

pub(super) fn setups(at_least: &str) -> String {
    SETUPS.replace("  workflows: [nightly]\n", &format!("  workflows: [nightly]\n{at_least}"))
}

pub(super) fn second() -> Pack {
    let nightly = NIGHTLY.replace("pack_version: 1", "pack_version: 2");
    Pack::embedded("hub", &[WATCH, REPAIR, &nightly], &AGENTS).unwrap().with_earlier(&[FIRST]).unwrap()
}

/// The first version is installed; `change` is what became of it since.
async fn installed(at_least: &str, change: impl FnOnce(&mut WorkflowDefinition)) -> Fixture {
    let hub = fixture_of(World::new(), second(), &setups(at_least), HubScopes::Ui, true);
    hub.nightly(json!({})).await.unwrap();
    let mut workflow = hub.workflow("hub-nightly").await.unwrap();
    workflow.pack_version = Some("1".into());
    let first: Value = serde_norway::from_str(FIRST).unwrap();
    workflow.steps = serde_json::from_value(first["steps"].clone()).unwrap();
    change(&mut workflow);
    hub.world.store.repository().put(&workflow).await.unwrap();
    hub
}

pub(super) const NEEDS_SECOND: &str = "  at_least: {nightly: 2}\n";

async fn need(hub: &Fixture) -> Option<Need> {
    hub.view().await.setups[2].needs.iter().find(|need| need.key == "workflow").cloned()
}

#[tokio::test]
async fn an_earlier_version_nobody_changed_is_updated_and_keeps_its_options() {
    for at_least in [NEEDS_SECOND, ""] {
        let hub = installed(at_least, |workflow| {
            workflow.steps[0].config.insert("schedule".into(), json!("0 5 * * *"));
        })
        .await;
        let shown = need(&hub).await;
        assert_eq!(
            shown.map(|need| (need.status, need.required)),
            at_least.contains('2').then_some((NeedStatus::Carrier, false))
        );
        assert_eq!(hub.view().await.setups[2].installed, at_least.is_empty());
        let applied = hub.nightly(json!({"zone": "Europe/Berlin"})).await.unwrap();
        assert_eq!(json!(applied.workflows[0].outcome), "updated");
        let stored = hub.workflow("hub-nightly").await.unwrap();
        assert_eq!((stored.pack_version.as_deref(), stored.steps.len()), (Some("2"), 2));
        let clock = &stored.steps[0].config;
        assert_eq!((&clock["schedule"], &clock["timezone"]), (&json!("0 5 * * *"), &json!("Europe/Berlin")));
        assert_eq!(stored.ownership.owner_id.as_deref(), Some("eve"));
        assert!(need(&hub).await.is_none() && hub.view().await.setups[2].installed);
        assert_eq!(json!(hub.nightly(json!({})).await.unwrap().workflows[0].outcome), "kept");
    }
}

#[tokio::test]
async fn a_switched_off_one_is_updated_and_stays_off() {
    let hub = installed(NEEDS_SECOND, |workflow| workflow.enabled = false).await;
    assert_eq!(json!(hub.nightly(json!({})).await.unwrap().workflows[0].outcome), "switched_off");
    let stored = hub.workflow("hub-nightly").await.unwrap();
    assert_eq!((stored.pack_version.as_deref(), stored.enabled), (Some("2"), false));
}

#[tokio::test]
async fn one_that_people_changed_stops_only_the_setup_that_needs_more() {
    let edit = |workflow: &mut WorkflowDefinition| workflow.description = "Mine".into();
    let hub = installed(NEEDS_SECOND, edit).await;
    let shown = need(&hub).await.unwrap();
    assert_eq!((shown.status, shown.required), (NeedStatus::User, true));
    let refused = hub.nightly(json!({"zone": "Europe/Berlin"})).await;
    assert!(matches!(&refused, Err(Error::Conflict(why)) if why.contains("needs version 2 of it")), "{refused:?}");
    let stored = hub.workflow("hub-nightly").await.unwrap();
    assert_eq!((stored.description.as_str(), &stored.steps[0].config["timezone"]), ("Mine", &json!("UTC")));

    let hub = installed("", edit).await;
    assert!(need(&hub).await.is_none());
    assert_eq!(json!(hub.nightly(json!({})).await.unwrap().workflows[0].outcome), "kept");
    assert_eq!(hub.workflow("hub-nightly").await.unwrap().description, "Mine");
}

#[test]
fn versions_that_make_no_sense_are_refused() {
    for bad in ["{nightly: 3}", "{watch: 1}", "{nope: 1}"] {
        assert!(Setups::parse(&setups(&format!("  at_least: {bad}\n")), &second()).is_err(), "{bad}");
    }
    let pack = || Pack::embedded("hub", &[NIGHTLY], &[]).unwrap();
    assert!(pack().with_earlier(&[FIRST]).is_err() && pack().with_earlier(&[WATCH]).is_err());
}
