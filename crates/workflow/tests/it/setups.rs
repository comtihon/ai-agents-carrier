//! What an integration ships is installed on request, beside what people made.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{AgentDefinition, Caller, Permission, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Error, Object, Result, Value};
use carrier_workflow::packs::setups::{
    Applied, Need, NeedStatus, Offer, Proposal, Scope, Selection, SetupSupport, Setups, SetupsView,
};
use carrier_workflow::packs::{Integration, IntegrationDeps, IntegrationScopes, IntegrationWorkflows, Pack};

use crate::support::{registry, user, TestAccess, World};

const WATCH: &str = "
default_key: watch
pack_version: 1
enabled: true
fail_on_quota: false
steps:
  - {id: a, type: work}
  - id: look
    type: dynamic
    agent_pool:
      - {agent_id: hub-reviewer, role: [reviewer, tester], categories: [validation]}
      - {role: researcher, optional: true, when: a}
";
const REPAIR: &str = "
default_key: repair
pack_version: 1
enabled: true
steps:
  - {id: a, type: work}
  - id: guard
    type: dynamic
    independent_of: [fix]
    agent_pool: [{agent_id: hub-reviewer, role: reviewer, categories: [validation]}]
  - id: fix
    type: dynamic
    agent_pool:
      - {agent_id: hub-coder, role: coder, categories: [execution]}
      - {agent_id: hub-reviewer, role: reviewer, categories: [validation]}
";
const AGENTS: [&str; 2] = ["{id: hub-reviewer, roles: [reviewer]}", "{id: hub-coder, roles: [coder]}"];
const SETUPS: &str = "
- key: watch
  name: Watch
  workflows: [watch]
  agents: [hub-reviewer]
  needs: [door]
  rules: [{name: watch}]
- key: repair
  name: Repair
  includes: [watch]
  workflows: [repair]
  agents: [hub-coder, hub-reviewer]
  rules: [{name: repair}]
";

/// An integration whose door is open or not.
struct HubSupport {
    open: bool,
    rules: Mutex<Vec<String>>,
    proposed: Mutex<Vec<String>>,
}

#[async_trait]
impl SetupSupport for HubSupport {
    async fn targets(&self) -> Result<Vec<String>> {
        Ok(vec!["acme/api".into()])
    }

    async fn needs(&self, keys: &[&str], _: &Scope) -> Result<Vec<Need>> {
        let need = |key: &&str| Need {
            key: (*key).to_owned(),
            target: None,
            title: "Door".into(),
            status: if self.open { NeedStatus::Done } else { NeedStatus::User },
            required: true,
            detail: "Open it.".into(),
            link: None,
            files: Vec::new(),
        };
        Ok(keys.iter().map(need).collect())
    }

    async fn has_rules(&self, rules: &[&Object]) -> Result<bool> {
        let there = self.rules.lock().unwrap();
        Ok(rules.iter().all(|rule| there.iter().any(|name| rule["name"] == name.as_str())))
    }

    async fn check_rules(&self, _: &[&Object], _: &[String]) -> Result<()> {
        Ok(())
    }

    async fn install_rules(&self, rules: &[&Object], _: &[String], _: Option<&str>) -> Result<Vec<String>> {
        let mut there = self.rules.lock().unwrap();
        let names = rules.iter().map(|rule| rule["name"].as_str().unwrap().to_owned());
        let new: Vec<String> = names.filter(|name| !there.contains(name)).collect();
        there.extend(new.clone());
        Ok(new)
    }

    async fn propose(&self, _: &[&str], scope: &Scope) -> Result<Vec<Proposal>> {
        self.proposed.lock().unwrap().extend(scope.targets.clone());
        Ok(Vec::new())
    }
}

struct HubScopes(bool);

#[async_trait]
impl IntegrationScopes for HubScopes {
    fn name(&self) -> &str {
        "hub"
    }

    fn label(&self) -> &str {
        "Hub"
    }

    async fn active_scope(&self, _: Option<&str>) -> Result<Option<String>> {
        Ok(self.0.then(|| "global".to_owned()))
    }

    async fn configured_scope(&self, _: Option<&str>) -> Result<Option<String>> {
        self.active_scope(None).await
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(self.active_scope(None).await?.into_iter().collect())
    }
}

struct Fixture {
    world: World,
    support: Arc<HubSupport>,
    service: IntegrationWorkflows,
}

fn fixture(configured: bool, open: bool) -> Fixture {
    let world = World::new();
    let support = Arc::new(HubSupport { open, rules: Mutex::default(), proposed: Mutex::default() });
    let pack = Pack::embedded("hub", &[WATCH, REPAIR], &AGENTS).unwrap();
    let offer = Offer { setups: Setups::parse(SETUPS, &pack).unwrap(), support: support.clone() };
    let deps = IntegrationDeps {
        registry: Arc::new(registry(&world.script)),
        workflows: Arc::new(world.store.repository::<WorkflowDefinition>()),
        agents: Arc::new(world.store.repository::<AgentDefinition>()),
        values: Arc::new(world.store.key_values()),
        access: Arc::new(TestAccess),
    };
    let hub = Integration { scopes: Arc::new(HubScopes(configured)), pack: Some(pack), offer: Some(offer) };
    Fixture { service: IntegrationWorkflows::new(deps, vec![hub]), support, world }
}

fn admin() -> Caller {
    user("eve", &[Permission::Write, Permission::SuperAdmin])
}

impl Fixture {
    async fn apply(&self, setups: &[&str]) -> Result<Applied> {
        let selection: Selection = serde_json::from_value(json!({"setups": setups, "targets": ["acme/api"]})).unwrap();
        self.service.apply_setups(&admin(), "hub", &selection).await
    }

    async fn view(&self) -> SetupsView {
        self.service.setups(&admin(), "hub", &Scope::default()).await.unwrap()
    }

    async fn agent(&self, agent: Value) {
        let agent: AgentDefinition = serde_json::from_value(agent).unwrap();
        self.world.store.repository::<AgentDefinition>().put(&agent).await.unwrap();
    }

    async fn workflow(&self, id: &str) -> Option<WorkflowDefinition> {
        self.world.store.repository::<WorkflowDefinition>().get(id).await.unwrap()
    }
}

#[tokio::test]
async fn nothing_is_there_before_somebody_selects_it() {
    let hub = fixture(true, true);
    assert!(hub.service.seed().await.is_empty());
    // Resetting the default workflows does not install them either.
    assert_eq!(
        json!(hub.service.recreate(&admin(), "hub", None).await.unwrap()),
        json!({"recreated": [], "created": []})
    );
    assert!(hub.workflow("hub-watch").await.is_none());
    assert!(hub.view().await.suggested);

    let applied = hub.apply(&["watch"]).await.unwrap();
    let created = |id: &str| json!([{"id": id, "outcome": "created"}]);
    assert_eq!((json!(applied.agents), json!(applied.workflows)), (created("hub-reviewer"), created("hub-watch")));
    assert_eq!(applied.rules, ["watch"]);
    let watch = hub.workflow("hub-watch").await.unwrap();
    assert!(watch.enabled && !watch.fail_on_quota);
    assert_eq!((watch.integration.as_deref(), watch.ownership.owner_id.as_deref()), (Some("hub"), Some("eve")));
    assert!(hub.workflow("hub-repair").await.is_none());
    let agent = hub.world.store.repository::<AgentDefinition>().get("hub-reviewer").await.unwrap().unwrap();
    // A public agent without an owner could be changed by everyone.
    assert_eq!((agent.is_shipped(), agent.ownership.owner_id.as_deref()), (true, Some("eve")));

    let view = hub.view().await;
    assert_eq!((view.suggested, view.setups[0].installed, view.setups[1].installed), (false, true, false));
    assert!(hub.support.proposed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn applying_again_changes_nothing_people_edited() {
    let hub = fixture(true, true);
    hub.apply(&["watch"]).await.unwrap();
    let mut watch = hub.workflow("hub-watch").await.unwrap();
    (watch.enabled, watch.description) = (false, "Mine".into());
    hub.world.store.repository::<WorkflowDefinition>().put(&watch).await.unwrap();
    let edited = json!({"id": "hub-reviewer", "name": "Mine", "managed_by": "integration:hub"});
    hub.agent(edited).await;

    let applied = hub.apply(&["repair", "watch"]).await.unwrap();
    assert_eq!(applied.setups, ["watch", "repair"]);
    assert_eq!(applied.rules, ["repair"]);
    let outcomes: Vec<Value> = applied.workflows.iter().map(|w| json!(w.outcome)).collect();
    assert_eq!(outcomes, ["switched_off", "created"]);
    let kept = hub.workflow("hub-watch").await.unwrap();
    assert_eq!((kept.enabled, kept.description.as_str()), (false, "Mine"));
    let agent = hub.world.store.repository::<AgentDefinition>().get("hub-reviewer").await.unwrap().unwrap();
    assert_eq!(agent.name, "Mine");
}

#[tokio::test]
async fn what_somebody_made_under_our_id_stops_the_setup() {
    let hub = fixture(true, true);
    hub.agent(json!({"id": "hub-coder", "name": "Somebody's"})).await;
    let refused = hub.apply(&["repair"]).await;
    assert!(matches!(&refused, Err(Error::Conflict(why)) if why.contains("hub-coder")), "{refused:?}");
    assert!(hub.workflow("hub-watch").await.is_none() && hub.support.rules.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_view_says_who_will_work() {
    let hub = fixture(true, true);
    let places = |view: SetupsView| -> Vec<Value> {
        let agents = &view.setups[0].agents;
        agents.iter().map(|a| json!([a.agent_id, a.shipped, a.passed_over])).collect()
    };
    assert_eq!(places(hub.view().await), [json!(["hub-reviewer", true, []]), json!([null, false, []])]);
    hub.agent(json!({"id": "strict", "roles": ["tester"], "owner_id": "eve"})).await;
    hub.agent(json!({"id": "open", "roles": ["researcher"], "visibility": "public"})).await;
    assert_eq!(places(hub.view().await), [json!(["strict", false, []]), json!([null, false, ["open"]])]);
}

/// The coder of a step may be the only other reviewer: not of its own work.
#[tokio::test]
async fn the_view_says_for_each_step_who_will_work() {
    let hub = fixture(true, true);
    let places = |view: SetupsView| -> Vec<Value> {
        let row = |a: &carrier_workflow::packs::setups::Casting| {
            let steps: Vec<&str> = a.steps.iter().filter(|s| s.workflow == "repair").map(|s| s.step.as_str()).collect();
            json!([a.roles[0], a.agent_id, steps])
        };
        view.setups[1].agents.iter().map(row).filter(|row| row[2] != json!([])).collect()
    };
    let shipped = [json!(["reviewer", "hub-reviewer", ["guard", "fix"]]), json!(["coder", "hub-coder", ["fix"]])];
    assert_eq!(places(hub.view().await), shipped);
    let both = |id: &str| json!({"id": id, "roles": ["coder", "reviewer"], "owner_id": "eve"});
    hub.agent(both("all-rounder")).await;
    let expected = [json!(["reviewer", "hub-reviewer", ["guard", "fix"]]), json!(["coder", "all-rounder", ["fix"]])];
    assert_eq!(places(hub.view().await), expected);
    // Optional places are told apart, and those the case at hand decides about.
    let watch = &hub.view().await.setups[0].agents;
    let kinds: Vec<_> = watch.iter().map(|a| (a.optional, a.conditional)).collect();
    assert_eq!(kinds, [(false, false), (true, true)]);
}

#[tokio::test]
async fn a_missing_requirement_or_a_bad_selection_installs_nothing() {
    let closed = fixture(true, false);
    assert!(matches!(closed.apply(&["watch"]).await, Err(Error::Conflict(why)) if why.contains("Door: Open it.")));
    let hub = fixture(true, true);
    for setups in [&[][..], &["unknown"]] {
        assert!(matches!(hub.apply(setups).await, Err(Error::Invalid(_))));
    }
    assert!(matches!(fixture(false, true).apply(&["watch"]).await, Err(Error::Conflict(_))));
    assert!(!fixture(false, true).view().await.suggested);
}

#[tokio::test]
async fn skipping_is_remembered_and_can_be_undone() {
    let hub = fixture(true, true);
    hub.service.skip_setups(&admin(), "hub", true).await.unwrap();
    let view = hub.view().await;
    assert!(view.skipped && !view.suggested);
    hub.service.skip_setups(&admin(), "hub", false).await.unwrap();
    assert!(hub.view().await.suggested);
}

#[tokio::test]
async fn only_administrators_of_the_integration_set_it_up() {
    let hub = fixture(true, true);
    let ada = user("ada", &[Permission::Write]);
    let selection = Selection { setups: vec!["watch".into()], ..Selection::default() };
    let refused = [
        hub.service.setups(&ada, "hub", &Scope::default()).await.err(),
        hub.service.skip_setups(&ada, "hub", true).await.err(),
        hub.service.apply_setups(&ada, "hub", &selection).await.err(),
    ];
    assert!(refused.iter().all(|error| matches!(error, Some(Error::Forbidden(_)))), "{refused:?}");
}

#[test]
fn a_manifest_that_names_what_is_not_there_is_refused() {
    let pack = Pack::embedded("hub", &[WATCH], &AGENTS).unwrap();
    for bad in [
        "[{key: a, name: A, workflows: [nope]}]",
        "[{key: a, name: A, agents: [nope]}]",
        "[{key: a, name: A, includes: [b]}, {key: b, name: B}]",
        "[{key: a, name: A}, {key: a, name: A}]",
        "[{key: a, name: A, typo: 1}]",
    ] {
        assert!(Setups::parse(bad, &pack).is_err(), "{bad}");
    }
}
