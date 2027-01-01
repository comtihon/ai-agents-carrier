//! What an integration ships is installed on request, beside what people made.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{AgentDefinition, Caller, Permission, WorkflowDefinition};
use carrier_core::ports::{KeyValueStore, Repository};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_workflow::packs::setups::{
    Applied, Need, NeedStatus, Offer, Proposal, Scope, Selection, SetupSupport, Setups, SetupsView,
};
use carrier_workflow::packs::{Integration, IntegrationDeps, IntegrationScopes, IntegrationWorkflows, Pack};

use crate::support::{registry, user, TestAccess, World};

mod builtin;
mod deployed;
mod privacy;
mod versions;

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
const NIGHTLY: &str = r#"
default_key: nightly
pack_version: 1
enabled: true
steps:
  - {id: clock, type: cron, schedule: "0 0 * * *", timezone: UTC}
  - {id: sweep, type: work, mode: auto, places: [], settings: {}}
"#;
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
- key: nightly
  name: Nightly
  workflows: [nightly]
  needs: [door]
  options:
    - {key: schedule, name: When, type: schedule, sets: {workflow: nightly, step: clock, field: schedule}}
    - {key: zone, name: Zone, type: time_zone, sets: {workflow: nightly, step: clock, field: timezone}}
    - key: mode
      name: Which
      type: choice
      choices: [{value: auto, name: All}, {value: only, name: Listed}]
      sets: {workflow: nightly, step: sweep, field: mode}
    - {key: places, name: Places, type: targets, sets: {workflow: nightly, step: sweep, field: places}}
    - key: settings
      name: Settings
      type: target_settings
      fields: [{key: branch, name: Branch}, {key: follow, name: Follow, choices: [{value: tip, name: Tip}]}]
      sets: {workflow: nightly, step: sweep, field: settings}
    - {key: build, name: Build, type: text}
    - {key: merge, name: Merge, type: choice, choices: [{value: 'no', name: 'No'}, {value: 'yes', name: 'Yes'}]}
";

/// An integration whose door is open or not.
struct HubSupport {
    open: bool,
    rules: Mutex<Vec<String>>,
    proposed: Mutex<Vec<String>>,
    /// The options the prerequisites were asked with last.
    options: Mutex<Object>,
}

#[async_trait]
impl SetupSupport for HubSupport {
    async fn targets(&self) -> Result<Vec<String>> {
        Ok(vec!["acme/api".into()])
    }

    async fn needs(&self, keys: &[&str], scope: &Scope) -> Result<Vec<Need>> {
        *self.options.lock().unwrap() = scope.options.clone();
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
        assert!(!rules.is_empty(), "there is nothing to install");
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

/// Where the hub is configured, if it is.
#[derive(Clone, Copy, PartialEq)]
enum HubScopes {
    Nowhere,
    Ui,
    Deployment,
    /// In the UI, and agents reach repositories through it.
    Git,
}

#[async_trait]
impl IntegrationScopes for HubScopes {
    fn name(&self) -> &str {
        "hub"
    }

    fn label(&self) -> &str {
        "Hub"
    }

    fn is_git(&self) -> bool {
        *self == Self::Git
    }

    async fn active_scope(&self, _: Option<&str>) -> Result<Option<String>> {
        Ok((*self != Self::Nowhere).then(|| "global".to_owned()))
    }

    async fn configured_scope(&self, _: Option<&str>) -> Result<Option<String>> {
        self.active_scope(None).await
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(self.active_scope(None).await?.into_iter().collect())
    }

    async fn is_deployed(&self) -> Result<bool> {
        Ok(*self == Self::Deployment)
    }
}

struct Fixture {
    world: World,
    support: Arc<HubSupport>,
    service: IntegrationWorkflows,
}

fn fixture(configured: bool, open: bool) -> Fixture {
    let scopes = if configured { HubScopes::Ui } else { HubScopes::Nowhere };
    fixture_of(World::new(), first(), SETUPS, scopes, open)
}

fn first() -> Pack {
    Pack::embedded("hub", &[WATCH, REPAIR, NIGHTLY], &AGENTS).unwrap()
}

fn fixture_of(world: World, pack: Pack, setups: &str, scopes: HubScopes, open: bool) -> Fixture {
    let support =
        Arc::new(HubSupport { open, rules: Mutex::default(), proposed: Mutex::default(), options: Mutex::default() });
    let offer = Offer { setups: Setups::parse(setups, &pack).unwrap(), support: support.clone() };
    let deps = IntegrationDeps {
        registry: Arc::new(registry(&world.script)),
        workflows: Arc::new(world.store.repository::<WorkflowDefinition>()),
        agents: Arc::new(world.store.repository::<AgentDefinition>()),
        values: Arc::new(world.store.key_values()),
        access: Arc::new(TestAccess),
    };
    let hub = Integration { scopes: Arc::new(scopes), pack: Some(pack), offer: Some(offer) };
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
        "[{key: a, name: A, workflows: [watch], at_least: {watch: 2}}]",
        "[{key: a, name: A, workflows: [watch]}, {key: b, name: B, at_least: {watch: 1}}]",
        "[{key: a, name: A, options: [{key: x, name: X, type: text, sets: {workflow: nope, step: a, field: b}}]}]",
        "[{key: a, name: A, options: [{key: x, name: X, type: text, sets: {workflow: watch, step: a, field: b}}]}]",
        "[{key: a, name: A, options: [{key: x, name: X, type: choice}]}]",
        "[{key: a, name: A, options: [{key: x, name: X, type: text}]},
          {key: b, name: B, options: [{key: x, name: Y, type: text}]}]",
    ] {
        assert!(Setups::parse(bad, &pack).is_err(), "{bad}");
    }
    let included = "[{key: a, name: A, workflows: [watch]}, {key: b, name: B, includes: [a], at_least: {watch: 1}}]";
    Setups::parse(included, &pack).unwrap();
}

impl Fixture {
    async fn nightly(&self, options: Value) -> Result<Applied> {
        let selection: Selection = serde_json::from_value(json!({"setups": ["nightly"], "options": options})).unwrap();
        self.service.apply_setups(&admin(), "hub", &selection).await
    }

    /// `[default, value]` of an option.
    async fn option(&self, key: &str) -> Value {
        let view = self.view().await;
        let found = view.setups[2].options.iter().find(|view| view.option.key == key).unwrap();
        json!([found.default, found.value])
    }
}

#[tokio::test]
async fn a_scheduled_workflow_needs_no_targets_and_is_installed_as_chosen() {
    let hub = fixture(true, true);
    assert_eq!(hub.option("schedule").await, json!(["0 0 * * *", "0 0 * * *"]));
    let chosen = json!({"schedule": " 30 3 * * * ", "places": ["ACME/api", "acme/api"], "mode": null, "build": "b.yml",
        "settings": {"Acme/Api": {"branch": " staging ", "follow": ""}}});
    let applied = hub.nightly(chosen).await.unwrap();
    assert_eq!(json!(applied.workflows), json!([{"id": "hub-nightly", "outcome": "created"}]));
    let steps = hub.workflow("hub-nightly").await.unwrap().steps;
    assert_eq!((&steps[0].config["schedule"], &steps[0].config["timezone"]), (&json!("30 3 * * *"), &json!("UTC")));
    assert_eq!((&steps[1].config["places"], &steps[1].config["mode"]), (&json!(["acme/api"]), &json!("auto")));
    assert_eq!(steps[1].config["settings"], json!({"acme/api": {"branch": "staging"}}));
    // The prerequisites are asked with everything that is in effect.
    let asked = hub.support.options.lock().unwrap().clone();
    assert_eq!((&asked["mode"], &asked["build"]), (&json!("auto"), &json!("b.yml")));
    assert_eq!(hub.option("build").await, json!([null, "b.yml"]));
    // A choice nothing stores is the first one until somebody says otherwise.
    assert_eq!((hub.option("merge").await, &asked["merge"]), (json!(["no", "no"]), &json!("no")));
}

#[tokio::test]
async fn only_options_that_were_changed_are_written_into_an_installed_workflow() {
    let hub = fixture(true, true);
    hub.nightly(json!({})).await.unwrap();
    let workflows = hub.world.store.repository::<WorkflowDefinition>();
    let mut edited = hub.workflow("hub-nightly").await.unwrap();
    edited.description = "Mine".into();
    edited.steps[0].config.insert("schedule".into(), json!("0 5 * * *"));
    // Carrier lost its access since; saying it again is no change.
    edited.steps[1].config.insert("places".into(), json!(["acme/gone"]));
    workflows.put(&edited).await.unwrap();
    assert_eq!(hub.option("schedule").await, json!(["0 0 * * *", "0 5 * * *"]));

    let outcome = |applied: Applied| json!(applied.workflows[0].outcome);
    let same = json!({"schedule": "0 5 * * *", "places": ["acme/gone"]});
    assert_eq!(outcome(hub.nightly(same).await.unwrap()), "kept");
    let applied = hub.nightly(json!({"zone": "Europe/Berlin", "places": ["acme/gone"]})).await.unwrap();
    assert_eq!(outcome(applied), "updated");
    let stored = hub.workflow("hub-nightly").await.unwrap();
    assert_eq!((stored.description.as_str(), &stored.steps[0].config["schedule"]), ("Mine", &json!("0 5 * * *")));
    assert_eq!(stored.steps[0].config["timezone"], "Europe/Berlin");

    // A step somebody removed does not come back by itself.
    edited.steps.remove(0);
    workflows.put(&edited).await.unwrap();
    assert_eq!(hub.option("zone").await, json!(["UTC", null]));
    assert!(matches!(hub.nightly(json!({"zone": "UTC"})).await, Err(Error::Conflict(why)) if why.contains("\"Zone\"")));
    assert_eq!(outcome(hub.nightly(json!({"zone": null})).await.unwrap()), "kept");
}

/// Else applying a setup again would do without what was chosen.
#[tokio::test]
async fn answers_no_workflow_stores_are_remembered() {
    let hub = fixture(true, true);
    let asked = || {
        let options = hub.support.options.lock().unwrap();
        (options.get("build").cloned(), options["merge"].clone())
    };
    // Looking is not choosing.
    let scope: Scope = serde_json::from_value(json!({"options": {"merge": "yes", "build": "b.yml"}})).unwrap();
    hub.service.setups(&admin(), "hub", &scope).await.unwrap();
    assert_eq!(asked(), (Some(json!("b.yml")), json!("yes")));
    assert_eq!((hub.option("merge").await, hub.option("build").await), (json!(["no", "no"]), json!([null, null])));

    hub.nightly(json!({"merge": "yes", "build": "b.yml"})).await.unwrap();
    assert_eq!((hub.option("merge").await, hub.option("build").await), (json!(["no", "yes"]), json!([null, "b.yml"])));
    let again = hub.nightly(json!({})).await.unwrap();
    assert_eq!((asked(), json!(again.workflows[0].outcome)), ((Some(json!("b.yml")), json!("yes")), json!("kept")));

    // Only an answer changes it; an empty one takes it back.
    hub.nightly(json!({"merge": "no", "build": ""})).await.unwrap();
    hub.nightly(json!({})).await.unwrap();
    assert_eq!(asked(), (None, json!("no")));
    assert_eq!((hub.option("merge").await, hub.option("build").await), (json!(["no", "no"]), json!([null, null])));

    // An answer a later version does not offer any more does not count.
    hub.world.store.key_values().set("integration_setups_answers", "hub:merge", json!("maybe"), None).await.unwrap();
    assert_eq!(hub.option("merge").await, json!(["no", "no"]));
}

#[tokio::test]
async fn an_option_that_makes_no_sense_installs_nothing() {
    let hub = fixture(true, true);
    for (bad, why) in [
        (json!({"typo": 1}), "unknown option 'typo'"),
        (json!({"schedule": "daily"}), "5 fields"),
        (json!({"merge": "maybe"}), "\"Merge\": use no, yes"),
        (json!({"merge": true}), "a text"),
        (json!({"schedule": 5}), "a text"),
        (json!({"zone": "Berlin"}), "Europe/Berlin"),
        (json!({"mode": "some"}), "use auto, only"),
        (json!({"places": ["evil/api"]}), "no access to 'evil/api'"),
        (json!({"places": "acme/api"}), "a list"),
        (json!({"settings": {"acme/api": {"typo": "x"}}}), "unknown setting 'typo'"),
        (json!({"settings": {"acme/api": {"follow": "x"}}}), "\"Follow\" is one of tip"),
        (json!({"settings": {"evil/api": {"branch": "x"}}}), "no access"),
    ] {
        let refused = hub.nightly(bad.clone()).await;
        assert!(matches!(&refused, Err(Error::Invalid(text)) if text.contains(why)), "{bad}: {refused:?}");
    }
    assert!(hub.workflow("hub-nightly").await.is_none());
}

#[tokio::test]
async fn the_view_says_whether_targets_have_to_be_selected() {
    let hub = fixture(true, true);
    let shown: Vec<bool> = hub.view().await.setups.iter().map(|setup| setup.needs_targets).collect();
    assert_eq!(shown, [true, true, false]);
    // As applying them does.
    for (setup, needs_targets) in ["watch", "repair", "nightly"].into_iter().zip(shown) {
        let selection = Selection { setups: vec![setup.into()], ..Selection::default() };
        let refused = hub.service.apply_setups(&admin(), "hub", &selection).await;
        assert_eq!(matches!(&refused, Err(Error::Invalid(why)) if why.contains("targets")), needs_targets, "{setup}");
    }
}
