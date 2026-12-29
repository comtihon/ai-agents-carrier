//! Autoclean through the HTTP API and its system workflow. It deletes what
//! people made, so most of this is about what it must leave alone.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use carrier_agents::model::RuntimePool;
use carrier_core::model::{AgentDefinition, Caller, Document, Run, RunStatus, WorkflowDefinition};
use carrier_core::ports::{Repository, StartRun, UsageCount, UsageKey, UsageKind, UsageRecord};
use carrier_core::{json, Result, Value};
use carrier_server::app::{Foundation, Plugin};
use carrier_server::plugins::autoclean::{AutocleanPlugin, CleanedKind, LastUse};
use carrier_steps::approvals::ApprovalCase;
use carrier_steps::scripts::ScriptDefinition;
use carrier_store::Store;
use chrono::{DateTime, TimeDelta, Utc};

use crate::access::{Guarded, ADMINS_WRITE};
use crate::support::Api;

const AUTOCLEAN: &str = "/api/v1/autoclean";
const SETTINGS: &str = "/api/v1/settings/autoclean";

/// Scripts and agents by the days since they were last used.
struct Used(BTreeMap<String, i64>);

#[async_trait]
impl LastUse for Used {
    async fn last_used(&self, _: CleanedKind) -> Result<BTreeMap<String, DateTime<Utc>>> {
        Ok(self.0.iter().map(|(id, days)| (id.clone(), ago(*days))).collect())
    }
    async fn recorded_since(&self) -> Result<Option<DateTime<Utc>>> {
        Ok(Some(ago(1000)))
    }
}

fn ago(days: i64) -> DateTime<Utc> {
    // Whole seconds: stores keep no finer ones than milliseconds.
    let now = DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    now - TimeDelta::days(days)
}

fn in_100_days() -> DateTime<Utc> {
    Utc::now() + TimeDelta::days(100)
}

struct World {
    api: Api,
    store: Store,
    agents: Arc<dyn Repository<AgentDefinition>>,
    workflows: Arc<dyn Repository<WorkflowDefinition>>,
}

impl World {
    async fn new(used: &[(&str, i64)]) -> Self {
        let used = used.iter().map(|(id, days)| ((*id).to_owned(), *days)).collect();
        Self::with(AutocleanPlugin::new(Arc::new(Used(used)))).await
    }

    /// Stores say themselves when a run last changed, so runs only get old by
    /// a clock that is ahead.
    async fn later() -> Self {
        Self::with(AutocleanPlugin::default().with_clock(in_100_days)).await
    }

    async fn with(plugin: AutocleanPlugin) -> Self {
        let foundation = Foundation::memory(&[]).unwrap();
        let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(plugin)];
        let (store, workflows) = (foundation.store.clone(), Arc::clone(&foundation.workflows));
        let api = Api::from(foundation, plugins).await;
        api.app.services.integrations.seed().await;
        Self { api, agents: store.repository(), workflows, store }
    }

    async fn put<T: Document>(&self, item: Value) {
        let stored: Arc<dyn Repository<T>> = self.store.repository();
        stored.put(&serde_json::from_value(item).unwrap()).await.unwrap();
    }

    async fn script(&self, id: &str, more: Value) {
        let old = ago(400);
        let mut script = json!({ "id": id, "name": id, "code": "x = 1", "visibility": "public",
                                 "created_at": old, "updated_at": old });
        script.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        self.put::<ScriptDefinition>(script).await;
    }

    async fn agent(&self, id: &str, more: Value) {
        let old = ago(400);
        let mut agent = json!({ "id": id, "name": format!("Agent {id}"), "visibility": "public",
                                "created_at": old, "updated_at": old });
        agent.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        self.agents.put(&serde_json::from_value(agent).unwrap()).await.unwrap();
    }

    async fn run(&self, id: &str, status: RunStatus, days: i64) {
        self.store_run(Run { status, created_at: ago(days), updated_at: ago(days), ..Run::new(id, "w", "") }).await;
    }

    async fn store_run(&self, run: Run) {
        self.store.runs().create(&run).await.unwrap();
    }

    async fn pin(&self, kind: &str, id: &str) {
        let done = self.api.call("PUT", &format!("{AUTOCLEAN}/pins/{kind}/{id}"), None).await;
        assert_eq!(done.status.as_u16(), 204);
    }

    async fn exists(&self, id: &str) -> bool {
        self.store.runs().get(id).await.unwrap().is_some()
    }

    /// What somebody has not published yet.
    async fn draft(&self, id: &str, steps: Value) {
        let body = json!({ "definition": { "name": id, "steps": steps } });
        let saved = self.api.call("PUT", &format!("/api/v1/drafts/workflows/{id}"), Some(&body)).await;
        assert!(saved.status.is_success(), "{}", saved.json());
    }

    async fn rules(&self, settings: Value) {
        let body = json!({ "value": settings });
        self.api.call("PUT", SETTINGS, Some(&body)).await.expect(200);
    }

    async fn preview(&self, settings: Value) -> Value {
        self.api.post(&format!("{AUTOCLEAN}/preview"), settings).await.expect(200)
    }

    /// Run the system workflow.
    async fn pass(&self) -> Run {
        let services = &self.api.app.services;
        let workflows = services.workflows.list(&Caller::System).await.unwrap();
        let shipped = |workflow: &&WorkflowDefinition| workflow.default_key.as_deref() == Some("autoclean");
        let workflow_id = workflows.iter().find(shipped).expect("no autoclean workflow").id.clone();
        let request = StartRun { workflow_id, ..StartRun::default() };
        let run = services.runs.start_as(&Caller::System, request).await.unwrap();
        services.runs.idle().await;
        services.runs.get(&Caller::System, &run.id).await.unwrap()
    }

    /// What the job said.
    async fn sweep(&self) -> Value {
        let run = self.pass().await;
        assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
        run.state["result"].clone()
    }

    async fn refuses_to_sweep(&self) {
        let run = self.pass().await;
        assert_eq!(run.status, RunStatus::Failed, "{:?}", run.state);
    }

    async fn script_ids(&self) -> Vec<String> {
        let stored: Arc<dyn Repository<ScriptDefinition>> = self.store.repository();
        let mut ids: Vec<_> = stored.list().await.unwrap().into_iter().map(|script| script.id).collect();
        ids.sort();
        ids
    }

    async fn agent_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.agents.list().await.unwrap().into_iter().map(|agent| agent.id).collect();
        ids.sort();
        ids
    }
}

fn everything() -> Value {
    json!({ "runs": { "enabled": true, "combine": "or", "successful": true, "failed": true,
                      "older_than": { "value": 1, "unit": "hours" } } })
}

#[tokio::test]
async fn nothing_is_deleted_until_somebody_says_so() {
    let world = World::new(&[("old", 400)]).await;
    world.script("old", json!({})).await;
    world.agent("old", json!({})).await;
    world.run("old", RunStatus::Completed, 400).await;
    let done = world.sweep().await;
    assert_eq!((&done["scripts"], &done["agents"], &done["runs"]), (&json!(0), &json!(0), &json!(0)));
    assert_eq!((world.script_ids().await, world.exists("old").await), (vec!["old".to_owned()], true));
    assert!(world.agent_ids().await.contains(&"old".to_owned()));
    let log = world.api.get(&format!("{AUTOCLEAN}/log")).await.expect(200);
    assert_eq!(log["entries"], json!([]));
}

#[tokio::test]
async fn runs_that_are_needed_stay_under_the_widest_rule() {
    let world = World::later().await;
    world.rules(everything()).await;
    for status in RunStatus::INCOMPLETE {
        world.run(&format!("{status:?}"), status, 400).await;
    }
    let child = |id: &str, parent: &str, status| Run {
        parent_run_id: Some(parent.into()),
        status,
        created_at: ago(400),
        updated_at: ago(400),
        ..Run::new(id, "w", "")
    };
    // Started by one that goes on, also two levels up, and one that started one.
    world.store_run(child("child", "WaitingAgent", RunStatus::Completed)).await;
    world.store_run(child("grandchild", "child", RunStatus::Completed)).await;
    world.run("parent", RunStatus::Completed, 400).await;
    world.store_run(child("open-child", "parent", RunStatus::WaitingApproval)).await;
    // Its approval is not decided.
    world.run("undecided", RunStatus::Failed, 400).await;
    world.put::<ApprovalCase>(json!({ "id": "c1", "status": "pending", "run_id": "undecided" })).await;
    world.run("decided", RunStatus::Failed, 400).await;
    world.put::<ApprovalCase>(json!({ "id": "c2", "status": "approved", "run_id": "decided" })).await;
    // In somebody's hands.
    let lease = Some(Utc::now() + TimeDelta::days(101));
    world.store_run(Run { lease_expires_at: lease, ..child("held", "", RunStatus::Failed) }).await;
    world.run("pinned", RunStatus::Completed, 400).await;
    world.pin("run", "pinned").await;
    world.run("free", RunStatus::Completed, 400).await;

    let preview = world.preview(everything()).await;
    assert_eq!(preview["runs"]["count"], 2, "{preview}");
    let done = world.sweep().await;
    assert_eq!((&done["runs"], &done["errors"]), (&json!(2), &json!([])));
    assert!(!world.exists("free").await && !world.exists("decided").await);
    for id in [
        "Running",
        "WaitingApproval",
        "WaitingAgent",
        "WaitingQuota",
        "child",
        "grandchild",
        "parent",
        "open-child",
        "undecided",
        "held",
        "pinned",
    ] {
        assert!(world.exists(id).await, "{id} was deleted");
    }
}

#[tokio::test]
async fn a_run_that_just_ended_stays() {
    let world = World::new(&[]).await;
    world.rules(everything()).await;
    world.run("now", RunStatus::Completed, 400).await;
    assert_eq!(world.sweep().await["runs"], 0);
    assert!(world.exists("now").await);
}

#[tokio::test]
async fn the_latest_runs_of_each_workflow_stay_under_or() {
    let world = World::later().await;
    let mut rule = everything();
    rule["runs"]["keep_latest"] = json!(3);
    world.rules(rule).await;
    for days in 1..=6 {
        world.run(&format!("w{days}"), RunStatus::Completed, days).await;
    }
    let other = |id: &str| Run {
        created_at: ago(300),
        updated_at: ago(300),
        status: RunStatus::Failed,
        ..Run::new(id, "x", "")
    };
    world.store_run(other("x1")).await;
    // Unfinished ones do not count as the latest.
    world.run("open", RunStatus::WaitingApproval, 0).await;
    assert_eq!(world.sweep().await["runs"], 3);
    for (id, stays) in [("w1", true), ("w3", true), ("w4", false), ("w6", false), ("x1", true), ("open", true)] {
        assert_eq!(world.exists(id).await, stays, "{id}");
    }
}

#[tokio::test]
async fn an_item_without_usage_data_is_never_unused() {
    let settings = json!({ "scripts": { "mode": "unused", "days": 30 }, "agents": { "mode": "both", "days": 30 } });
    let world = World::with(AutocleanPlugin::default()).await;
    world.script("a", json!({})).await;
    world.agent("a", json!({})).await;
    world.rules(settings.clone()).await;
    let preview = world.preview(settings).await;
    assert_eq!((&preview["scripts"]["count"], &preview["scripts"]["unknown"]), (&json!(0), &json!(1)));
    assert_eq!(preview["agents"]["count"], 0);
    world.sweep().await;
    assert_eq!(world.script_ids().await, ["a"]);
    assert!(world.agent_ids().await.contains(&"a".to_owned()));
    assert_eq!(world.api.get(AUTOCLEAN).await.expect(200)["usage_known"], false);
}

/// Whoever records it cannot say.
struct Unreadable;

#[async_trait]
impl LastUse for Unreadable {
    async fn last_used(&self, _: CleanedKind) -> Result<BTreeMap<String, DateTime<Utc>>> {
        Err(carrier_core::Error::Unavailable("no statistics".into()))
    }
    async fn recorded_since(&self) -> Result<Option<DateTime<Utc>>> {
        Ok(Some(ago(1000)))
    }
}

#[tokio::test]
async fn usage_that_cannot_be_read_ends_the_pass_before_it_deletes() {
    let world = World::with(AutocleanPlugin::new(Arc::new(Unreadable)).with_clock(in_100_days)).await;
    world.script("a", json!({})).await;
    world.agent("gone", json!({})).await;
    world.run("old", RunStatus::Completed, 0).await;
    let mut rules = everything();
    rules["scripts"] = json!({ "mode": "unused", "days": 30 });
    rules["agents"] = json!({ "mode": "unreferenced" });
    world.rules(rules).await;
    world.refuses_to_sweep().await;
    assert_eq!(world.script_ids().await, ["a"]);
    assert!(world.agent_ids().await.contains(&"gone".to_owned()) && world.exists("old").await);
}

/// Stored among the documents of another type, which cannot read it, or with
/// any fields.
macro_rules! broken {
    ($name:ident, $collection:literal, any) => {
        #[derive(Clone, serde::Serialize, serde::Deserialize)]
        struct $name {
            id: String,
            #[serde(flatten)]
            fields: carrier_core::Object,
        }
        impl Document for $name {
            const COLLECTION: &'static str = $collection;
            const KIND: &'static str = "any";
            fn id(&self) -> &str {
                &self.id
            }
        }
    };
    ($name:ident, $collection:literal) => {
        #[derive(Clone, serde::Serialize, serde::Deserialize)]
        struct $name {
            id: String,
            steps: u32,
            kind: u32,
            status: u32,
            roles: u32,
            members: u32,
        }
        impl Document for $name {
            const COLLECTION: &'static str = $collection;
            const KIND: &'static str = "broken";
            fn id(&self) -> &str {
                &self.id
            }
        }
    };
}
broken!(BrokenWorkflow, "workflow_definitions");
broken!(BrokenPin, "autoclean_pins");
broken!(BrokenCase, "approvals");
broken!(BrokenAgent, "agent_definitions");
broken!(BrokenPool, "acp_runtime_pools");
broken!(BrokenApp, "connected_apps");

async fn spoilt<T: Document>() {
    let world = World::later().await;
    world.script("a", json!({})).await;
    world.run("old", RunStatus::Completed, 0).await;
    let mut rules = everything();
    rules["scripts"] = json!({ "mode": "unreferenced" });
    world.rules(rules.clone()).await;
    world.put::<T>(json!({ "id": "b", "steps": 1, "kind": 1, "status": 1, "roles": 1, "members": 1 })).await;
    let preview = world.api.post(&format!("{AUTOCLEAN}/preview"), rules).await;
    assert!(!preview.status.is_success(), "{}: {}", T::COLLECTION, preview.json());
    world.refuses_to_sweep().await;
    assert_eq!(world.script_ids().await, ["a"], "{}", T::COLLECTION);
    assert!(world.exists("old").await, "{}", T::COLLECTION);
}

/// It might be what names or protects the item.
#[tokio::test]
async fn what_cannot_be_read_ends_the_pass_before_it_deletes() {
    spoilt::<BrokenWorkflow>().await;
    spoilt::<BrokenPin>().await;
    spoilt::<BrokenCase>().await;
    spoilt::<BrokenAgent>().await;
    spoilt::<BrokenPool>().await;
    spoilt::<BrokenApp>().await;
}

#[tokio::test]
async fn unused_scripts_go_and_protected_ones_stay() {
    let unused = ["gone", "synced", "pinned", "running", "edited"].map(|id| (id, 60));
    let world = World::new(&[&unused[..], &[("used", 3)]].concat()).await;
    world.script("gone", json!({})).await;
    world.script("used", json!({})).await;
    world.script("unknown", json!({})).await;
    world.script("synced", json!({ "source": { "repo_id": "market", "path": "scripts/synced.yaml" } })).await;
    world.script("edited", json!({ "updated_at": ago(2) })).await;
    world.script("pinned", json!({})).await;
    world.pin("script", "pinned").await;
    // A run that waits still needs it, although no workflow has it any more.
    world.script("running", json!({})).await;
    let step = json!({ "id": "p", "type": "python", "script_id": "running" });
    let definition = Some(json!({ "id": "w", "name": "W", "steps": [step] }));
    world
        .store_run(Run {
            status: RunStatus::WaitingApproval,
            workflow_definition: definition,
            ..Run::new("r", "w", "")
        })
        .await;

    let rules = json!({ "scripts": { "mode": "unused", "days": 30 } });
    assert_eq!(world.preview(rules.clone()).await["scripts"]["count"], 1);
    world.rules(rules).await;
    assert_eq!(world.sweep().await["scripts"], 1);
    assert_eq!(world.script_ids().await, ["edited", "pinned", "running", "synced", "unknown", "used"]);
}

broken!(AnySource, "data_source_definitions", any);
broken!(AnyIntegration, "integrations", any);
broken!(AnyApp, "connected_apps", any);

/// Not only workflows need scripts and agents, and nobody may record that.
#[tokio::test]
async fn what_is_needed_outside_of_workflows_stays_in_every_mode() {
    let names = ["source", "chat", "team-chat", "integration", "draft"];
    let used: Vec<(&str, i64)> = names.iter().chain(&["gone"]).map(|id| (*id, 400)).collect();
    for mode in ["unused", "unreferenced", "both"] {
        let world = World::new(&used).await;
        for id in names.iter().chain(&["gone"]) {
            world.script(id, json!({})).await;
            world.agent(id, json!({})).await;
        }
        let operation = json!({ "name": "read", "binding": { "script_id": "source" } });
        world.put::<AnySource>(json!({ "id": "crm", "kind": "python", "operations": [operation] })).await;
        let engine = |id: &str| json!({ "kind": "agent", "agent_id": id });
        let chat = json!({ "engine": engine("chat"), "teams": [{ "team_id": "t", "engine": engine("team-chat") }] });
        world.api.call("PUT", "/api/v1/settings/chat", Some(&json!({ "value": chat }))).await.expect(200);
        world.put::<AnyIntegration>(json!({ "id": "x", "agent_id": "integration" })).await;
        let steps = json!([{ "id": "s", "type": "python", "script_id": "draft" }, { "id": "t", "type": "agent", "agent_id": "draft" }]);
        world.draft("drafted", steps).await;

        world.rules(json!({ "scripts": { "mode": mode, "days": 30 }, "agents": { "mode": mode, "days": 30 } })).await;
        let done = world.sweep().await;
        assert_eq!((&done["scripts"], &done["agents"]), (&json!(1), &json!(1)), "{mode}");
        let agents = world.agent_ids().await;
        assert!(names.iter().all(|id| agents.iter().any(|agent| agent == id)), "{mode}: {agents:?}");
        assert!(!agents.contains(&"gone".to_owned()));
        assert_eq!(world.script_ids().await, ["chat", "draft", "integration", "source", "team-chat"], "{mode}");
    }
}

/// By its role, by who took that, through a pool, through a workflow it starts
/// and through its workflow as that is now.
#[tokio::test]
async fn agents_an_unfinished_run_needs_stay() {
    let needed = ["by-role", "cast", "pooled", "member", "in-child", "in-live"];
    let used: Vec<(&str, i64)> = needed.iter().map(|id| (*id, 400)).collect();
    // Without the run all of them go.
    for (status, left) in [(RunStatus::WaitingAgent, 6), (RunStatus::Completed, 0)] {
        let world = World::new(&used).await;
        for id in needed {
            world.agent(id, json!({})).await;
        }
        world.agent("by-role", json!({ "roles": ["surveyor"] })).await;
        world.agent("pooled", json!({ "default_runtime": "pool", "pool_id": "p" })).await;
        world.put::<RuntimePool>(json!({ "id": "p", "members": [{ "agent_id": "member" }] })).await;
        for (id, step) in [
            ("child", json!({ "id": "a", "type": "agent", "agent_id": "in-child" })),
            ("live", json!({ "id": "a", "type": "agent", "agent_id": "in-live" })),
        ] {
            let workflow = json!({ "id": id, "name": id, "steps": [step] });
            world.workflows.put(&serde_json::from_value(workflow).unwrap()).await.unwrap();
        }
        let steps = json!([
            { "id": "a", "type": "agent", "agent_id": "pooled" },
            { "id": "b", "type": "dynamic", "agent_pool": [{ "role": " Surveyor" }] },
            { "id": "c", "type": "workflow", "workflow_id": "child" },
        ]);
        let mut run = Run { status, ..Run::new("r", "live", "") };
        run.workflow_definition = Some(json!({ "name": "As it was", "steps": steps }));
        run.dynamic.insert("b".into(), json!({ "cast": { "tester": "cast" } }));
        world.store_run(run).await;

        world.rules(json!({ "agents": { "mode": "unused", "days": 30 } })).await;
        world.sweep().await;
        let agents = world.agent_ids().await;
        let stayed = needed.iter().filter(|id| agents.iter().any(|agent| agent == *id)).count();
        assert_eq!(stayed, left, "{status:?}: {agents:?}");
    }
}

/// The chat may be answered by whichever member of a pool is free.
#[tokio::test]
async fn the_members_of_a_pool_that_answers_in_the_chat_stay() {
    let world = World::new(&[("member", 400), ("gone", 400)]).await;
    world.agent("member", json!({})).await;
    world.agent("gone", json!({})).await;
    world.put::<RuntimePool>(json!({ "id": "p", "members": [{ "agent_id": "member" }] })).await;
    let chat = json!({ "value": { "engine": { "kind": "runtime", "pool_id": "p" } } });
    world.api.call("PUT", "/api/v1/settings/chat", Some(&chat)).await.expect(200);
    world.rules(json!({ "agents": { "mode": "unused", "days": 30 } })).await;
    assert_eq!(world.sweep().await["agents"], 1);
    assert!(world.agent_ids().await.contains(&"member".to_owned()));
}

/// The plugin as it is shipped goes by the usage statistics.
#[tokio::test]
async fn unused_goes_by_the_usage_statistics() {
    let use_of = |key: UsageKey| UsageRecord::now(key, UsageCount::once());
    let script = |id: &str| UsageKey { kind: UsageKind::Script, script_id: Some(id.into()), ..UsageKey::default() };
    let agent = UsageKey { kind: UsageKind::Agent, agent_id: Some("asked".into()), ..UsageKey::default() };
    let agent = UsageKey { member_id: Some("member".into()), ..agent };
    for (days, cleaned) in [(99, 1), (101, 0)] {
        let world = World::later().await;
        for id in ["old", "recent", "never"] {
            world.script(id, json!({})).await;
        }
        for id in ["asked", "member", "never"] {
            world.agent(id, json!({})).await;
        }
        let usage = &world.api.app.services.usage;
        usage.add(&use_of(script("old"))).await.unwrap();
        usage.add(&use_of(agent.clone())).await.unwrap();
        let recent = UsageRecord { at: Utc::now() + TimeDelta::days(50), ..use_of(script("recent")) };
        usage.add(&recent).await.unwrap();

        // Everything is seen from in 100 days, so a longer time than 100 days
        // is not covered by what was recorded.
        let rule = json!({ "mode": "unused", "days": days });
        let rules = json!({ "scripts": rule, "agents": rule });
        let preview = world.preview(rules.clone()).await;
        assert_eq!(preview["scripts"]["count"], cleaned, "{preview}");
        if cleaned > 0 {
            assert_eq!(preview["scripts"]["items"][0]["id"], "old");
            assert!(preview["scripts"]["items"][0]["last_used_at"].is_string(), "{preview}");
        }
        assert_eq!(world.api.get(AUTOCLEAN).await.expect(200)["usage_known"], true);
        world.rules(rules).await;
        let done = world.sweep().await;
        assert_eq!((&done["scripts"], &done["agents"]), (&json!(cleaned), &json!(cleaned * 2)), "{days}");
        assert!(world.script_ids().await.contains(&"never".to_owned()));
        assert!(world.agent_ids().await.contains(&"never".to_owned()));
    }
}

#[tokio::test]
async fn unreferenced_agents_go_and_named_ones_stay() {
    let world = World::new(&[]).await;
    for id in ["gone", "by-id", "by-role", "in-list", "at-the-end", "in-pool", "in-app"] {
        world.agent(id, json!({})).await;
    }
    world.agent("by-role", json!({ "roles": ["surveyor"] })).await;
    world.agent("shipped", json!({ "managed_by": "integration:github" })).await;
    world.agent("builtin", json!({ "builtin": true })).await;
    world.agent("new", json!({ "updated_at": ago(1) })).await;
    let workflow = json!({
        "id": "w", "name": "W", "visibility": "private", "owner_id": "somebody", "enabled": false,
        "steps": [
            { "id": "a", "type": "agent", "agent_id": "by-id" },
            { "id": "b", "type": "agent", "role": "surveyor" },
            { "id": "c", "type": "dynamic", "options": { "agents": ["in-list"] } },
        ],
        "on_finish": [{ "id": "d", "type": "agent", "agent_id": "at-the-end" }],
    });
    world.workflows.put(&serde_json::from_value(workflow).unwrap()).await.unwrap();
    world.put::<RuntimePool>(json!({ "id": "p", "members": [{ "agent_id": "in-pool" }] })).await;
    world.put::<AnyApp>(json!({ "id": "app", "kind": "immich", "agents": ["in-app"], "created_at": ago(9) })).await;
    let before = world.agent_ids().await;
    world.rules(json!({ "agents": { "mode": "unreferenced" } })).await;
    assert_eq!(world.sweep().await["agents"], 1);
    let after = world.agent_ids().await;
    assert_eq!(after, before.into_iter().filter(|id| id != "gone").collect::<Vec<_>>());
}

#[tokio::test]
async fn a_cleaned_item_comes_back_as_it_was_and_stays() {
    let world = World::new(&[]).await;
    world.script("tidy", json!({ "visibility": "private", "owner_id": "ann", "description": "Tidies" })).await;
    let stored: Arc<dyn Repository<ScriptDefinition>> = world.store.repository();
    let before = stored.get("tidy").await.unwrap();
    world.rules(json!({ "scripts": { "mode": "unreferenced" } })).await;
    world.sweep().await;
    assert!(world.script_ids().await.is_empty());

    let log = world.api.get(&format!("{AUTOCLEAN}/log")).await.expect(200);
    assert_eq!((&log["entries"][0]["scripts"], &log["entries"][0]["items"][0]["id"]), (&json!(1), &json!("tidy")));
    let trash = world.api.get(&format!("{AUTOCLEAN}/trash")).await.expect(200);
    let entry = &trash["items"][0];
    assert_eq!((&entry["kind"], &entry["item_id"]), (&json!("script"), &json!("tidy")));
    let path = format!("{AUTOCLEAN}/trash/{}/restore", entry["id"].as_str().unwrap());

    // Somebody made a new one meanwhile: that one stays.
    world.script("tidy", json!({ "code": "new" })).await;
    world.api.post(&path, json!({})).await.expect(409);
    assert_eq!(world.api.get(&format!("{AUTOCLEAN}/pins")).await.expect(200)["pins"], json!([]));
    stored.delete("tidy").await.unwrap();

    world.api.post(&path, json!({})).await.expect(200);
    assert_eq!(stored.get("tidy").await.unwrap(), before);
    world.api.post(&path, json!({})).await.expect(404);
    world.sweep().await;
    assert_eq!(world.script_ids().await, ["tidy"]);
}

#[tokio::test]
async fn settings_that_make_no_sense_are_refused_and_change_nothing() {
    let world = World::new(&[]).await;
    let good = json!({ "runs": { "enabled": true, "keep_latest": 5 } });
    let stored = world.api.call("PUT", SETTINGS, Some(&json!({ "value": good }))).await.expect(200);
    for wrong in [
        json!({ "runs": { "enabled": true } }),
        json!({ "runs": { "enabled": true, "successful": true, "failed": true, "combine": "and" } }),
        json!({ "scripts": { "mode": "unused", "days": 0 } }),
        json!({ "unknown": true }),
    ] {
        world.api.call("PUT", SETTINGS, Some(&json!({ "value": wrong }))).await.expect(422);
        world.api.post(&format!("{AUTOCLEAN}/preview"), wrong).await.expect(422);
    }
    let now = world.api.get(SETTINGS).await.expect(200);
    assert_eq!((&now["value"], &now["version"]), (&stored["value"], &stored["version"]));
}

#[tokio::test]
async fn only_super_admins_have_a_say() {
    let plugins: Vec<Box<dyn Plugin>> = vec![Box::new(AutocleanPlugin::default())];
    let guarded = Guarded::with(&ADMINS_WRITE, plugins).await;
    let (ann, root) = (guarded.token("ann", "WRITER"), guarded.token("root", "ADMIN"));
    for (method, path) in [
        ("GET", ""),
        ("POST", "/preview"),
        ("GET", "/log"),
        ("GET", "/trash"),
        ("POST", "/trash/x/restore"),
        ("GET", "/pins"),
        ("PUT", "/pins/script/x"),
        ("DELETE", "/pins/script/x"),
    ] {
        guarded.call(Some(&ann), method, &format!("{AUTOCLEAN}{path}"), json!({})).await.expect(403);
    }
    guarded.call(Some(&root), "GET", AUTOCLEAN, json!({})).await.expect(200);
}
