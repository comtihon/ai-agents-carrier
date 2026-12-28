//! Server-wide jobs with several brains, workflows, replicas and restarts.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Once};

use carrier_core::model::{Run, RunStatus, WorkflowDefinition};
use carrier_core::ports::{KeyValueStore, LeaseStore, MaintenanceJob, Repository};
use carrier_core::step::StepType;
use carrier_core::{json, Error, Object, Value};
use carrier_graph::{Node, NodeContext, NodeOutcome};
use carrier_store::memory::MemoryLeaseStore;
use carrier_workflow::packs::Pack;

use super::jobs::{first_server_phase, server_job};
use super::settings::server_of;
use super::tests::{brains_on, config, request, Fake};
use super::*;
use crate::shared::settings::IntegrationDoc;
use crate::testing::{context, done, MemoryKv, MemoryRepo, Runs, Starter};

const DAILY: &str = "0 4 * * *";

/// What survives a restart, and two brains: Personal (`t-p`) and Supply
/// (`t-sc`).
pub(super) struct Site {
    brains: BTreeMap<String, BrainDeployment>,
    /// Overrides of the UI.
    settings: Arc<MemoryRepo<IntegrationDoc>>,
    pub(super) values: Arc<dyn KeyValueStore>,
    pub(super) leases: Arc<dyn LeaseStore>,
    runs: Arc<Runs>,
    pub(super) workflows: Arc<MemoryRepo<WorkflowDefinition>>,
}

impl Site {
    pub(super) fn new(personal: BrainDeployment, supply: BrainDeployment) -> Self {
        Self {
            brains: [("t-p".to_owned(), personal), ("t-sc".to_owned(), supply)].into(),
            settings: Arc::default(),
            values: Arc::new(MemoryKv::default()),
            leases: Arc::new(MemoryLeaseStore::default()),
            runs: Arc::default(),
            workflows: Arc::default(),
        }
    }

    pub(super) fn on(fake: &Fake) -> Self {
        Self::new(fake.deployment("key-p"), fake.deployment("key-sc"))
    }

    /// Of one replica, or after a restart.
    pub(super) fn jobs(&self) -> Arc<ServerJobs> {
        self.jobs_reaching(&["127.0.0.1"])
    }

    /// Overrides with an address outside `internal` cannot be used.
    fn jobs_reaching(&self, internal: &[&str]) -> Arc<ServerJobs> {
        let config = BrainsConfig { teams: self.brains.clone(), ..config(None) };
        let brains = brains_on(config, &self.settings, internal);
        Arc::new(ServerJobs::new(ServerJobsDeps {
            brains,
            values: self.values.clone(),
            leases: self.leases.clone(),
            runs: self.runs.clone(),
            workflows: self.workflows.clone(),
        }))
    }

    pub(super) async fn enable(&self, job: &str, brains: &[&str]) {
        let brains = brains.iter().map(|b| (*b).to_owned()).collect();
        self.jobs().enable(job, &ServerJobRequest { brains }, Some("eve")).await.unwrap();
    }

    pub(super) fn start(&self, run: &str) {
        self.runs.0.lock().unwrap().push(Run::new(run, "wf", "x"));
    }

    pub(super) fn end(&self, run: &str) {
        let mut runs = self.runs.0.lock().unwrap();
        runs.iter_mut().find(|r| r.id == run).unwrap().status = RunStatus::Failed;
    }

    pub(super) fn node(&self, team: &str, step: Value) -> Arc<dyn Node> {
        let jobs = self.jobs();
        let kind: Arc<dyn StepType> = match step["type"].as_str() {
            Some("gbrain_call") => Arc::new(BrainCallStep::new(jobs)),
            _ => Arc::new(BrainMaintenanceStep::new(jobs)),
        };
        let workflow = of_team(team, "wf", json!([{"id": "t", "type": "cron", "schedule": DAILY}, step.clone()]));
        let step = serde_json::from_value(step).unwrap();
        kind.build(&step, &carrier_core::step::BuildContext { workflow: &workflow }).unwrap()
    }

    /// Runs `phase` for a workflow of `team` in run `run`.
    pub(super) async fn phase(&self, team: &str, run: &str, phase: &str, state: Value) -> Object {
        let node = self.node(team, json!({"id": "s", "type": "gbrain_maintenance", "phase": phase}));
        output(&node, run, state).await
    }
}

pub(super) fn of_team(team: &str, id: &str, steps: Value) -> WorkflowDefinition {
    serde_json::from_value(json!({"id": id, "name": id, "team_id": team, "enabled": true, "steps": steps})).unwrap()
}

pub(super) async fn output(node: &Arc<dyn Node>, run: &str, state: Value) -> Object {
    let mut update = done(node.run(NodeContext { run_id: run.into(), ..context(state) }).await);
    crate::testing::object(update.shift_remove("s").unwrap())
}

/// The state of a run its schedule started on that day.
pub(super) fn due(day: u32) -> Value {
    json!({"trigger_info": {"type": "cron", "step_id": "t", "scheduled_at": format!("2026-07-{day:02}T04:00:00+00:00")}})
}

pub(super) fn event(id: &str) -> Value {
    json!({"trigger_info": {"source": "gbrain", "type": "source_changed", "event_id": id}})
}

pub(super) fn reason(output: &Object) -> &str {
    assert_eq!((&output["ok"], &output["skipped"]), (&json!(true), &json!(true)), "{output:?}");
    output["reason"].as_str().unwrap()
}

/// The credentials that ran a phase, in order.
fn payers(fake: &Fake) -> Vec<String> {
    let calls = fake.state.calls.lock().unwrap();
    let mut payers: Vec<String> = calls.iter().map(|call| call.2.replace("Bearer ", "")).collect();
    payers.dedup();
    payers
}

#[test]
fn every_shipped_phase_is_where_it_belongs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../graphs/integrations/gbrain");
    let pack = Pack::load(&root, "gbrain").unwrap();
    for workflow in &pack.workflows {
        let key = workflow.default_key.as_str();
        for step in &workflow.definition.steps {
            let named = step.config.get("brain").and_then(Value::as_str);
            let phase = step.config.get("phase").or(step.config.get("arguments").and_then(|a| a.get("phase")));
            let Some(phase) = phase.and_then(Value::as_str) else { continue };
            assert_eq!(named.is_some(), workflow.per_server, "{key}: {}", step.id);
            // The one exception, which its file explains.
            if key != "sync-on-change" {
                assert_eq!(server_job(phase).is_some(), workflow.per_server, "{key}: {phase}");
            }
        }
        if let Some(origin) = &workflow.split_from {
            assert!(workflow.per_server && pack.workflows.iter().any(|w| w.default_key == *origin), "{key}");
        }
    }
    assert_eq!(pack.workflows.iter().filter(|w| w.per_server).count(), 7);
    assert_eq!(server_job("a_phase_of_tomorrow").unwrap().key, "maintenance");
}

#[test]
fn one_server_has_one_spelling() {
    let same = ["http://GBRAIN.internal:80/mcp/", "http://gbrain.internal./mcp", " http://gbrain.internal/mcp"];
    for url in same {
        assert_eq!(server_of(url), "gbrain.internal:80/mcp", "{url}");
    }
    assert_eq!(server_of("http://127.0.0.1:3131/mcp"), server_of("http://localhost:3131/mcp"));
    for other in ["http://gbrain.internal:3131/mcp", "http://gbrain.internal/two/mcp", "http://10.0.0.7/mcp"] {
        assert_ne!(server_of(other), "gbrain.internal:80/mcp");
    }
}

#[tokio::test]
async fn a_brain_that_is_not_enabled_never_runs_a_server_wide_phase() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    // New, and two of them: nobody has chosen yet.
    for brain in ["t-p", "t-sc"] {
        let skipped = site.phase(brain, "r0", "sync", due(1)).await;
        assert!(reason(&skipped).contains(&format!("'sync' is not enabled for brain '{brain}'")), "{skipped:?}");
    }
    site.enable("sync", &["t-sc"]).await;
    reason(&site.phase("t-p", "r1", "sync", json!({})).await);
    assert!(fake.calls("run_maintenance").is_empty());
    assert_eq!(site.phase("t-sc", "r2", "sync", json!({})).await["done"], true);
    // Neither the other jobs nor what concerns one source follow from that.
    reason(&site.phase("t-sc", "r2", "embed", json!({})).await);
    assert_eq!(site.phase("t-p", "r3", "extract", json!({})).await["brain"], "t-p");
    assert_eq!(payers(&fake), ["key-sc", "key-p"]);
}

#[tokio::test]
async fn one_scheduled_time_is_served_once() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    site.enable("sync", &["t-p", "t-sc"]).await;
    assert_eq!(site.phase("t-p", "r1", "sync", due(1)).await["batches"], 3);
    // The same schedule of the other brain's copy, after a restart.
    let twin = site.phase("t-sc", "r2", "sync", due(1)).await;
    assert!(reason(&twin).starts_with("run r1 already has 'sync'"), "{twin:?}");
    assert_eq!(fake.calls("run_maintenance").len(), 3);
    // Run r1 itself may go on, and other times, phases and people have a turn.
    for (run, phase, state) in
        [("r1", "sync", due(1)), ("r3", "sync", due(2)), ("r2", "embed", due(1)), ("r4", "sync", json!({}))]
    {
        site.enable("embed", &["t-sc"]).await;
        assert_eq!(site.phase("t-sc", run, phase, state).await.get("skipped"), None, "{run} {phase}");
    }
    // One event that both brains saw.
    assert_eq!(site.phase("t-p", "r5", "sync", event("e1")).await["done"], true);
    reason(&site.phase("t-sc", "r6", "sync", event("e1")).await);
    assert_eq!(site.phase("t-sc", "r7", "sync", event("e2")).await["done"], true);
}

#[tokio::test]
async fn replicas_that_start_together_run_it_once() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    site.enable("sync", &["t-p", "t-sc"]).await;
    site.start("r1");
    site.start("r2");
    let (a, b) = tokio::join!(site.phase("t-p", "r1", "sync", due(1)), site.phase("t-sc", "r2", "sync", due(1)));
    assert_eq!([&a, &b].iter().filter(|o| o.contains_key("skipped")).count(), 1, "{a:?} {b:?}");
    assert_eq!(fake.calls("run_maintenance").len(), 3);
}

#[tokio::test]
async fn brains_on_two_servers_do_not_wait_for_each_other() {
    let (one, two) = (Fake::start().await, Fake::start().await);
    let site = Site::new(one.deployment("key-p"), two.deployment("key-sc"));
    site.start("r1");
    site.start("r2");
    // Each has its server for itself, so nothing needs to be enabled.
    for (brain, run) in [("t-p", "r1"), ("t-sc", "r2")] {
        assert_eq!(site.phase(brain, run, "sync", due(1)).await["brain"], brain);
    }
    assert_eq!((payers(&one), payers(&two)), (vec!["key-p".into()], vec!["key-sc".into()]));
}

#[tokio::test]
async fn a_phase_agents_work_on_is_held_until_its_run_ends() {
    let fake = Fake::start().await;
    *fake.state.items.lock().unwrap() = vec![json!({"item_id": "i1"})];
    let site = Site::on(&fake);
    site.enable("synthesize", &["t-sc"]).await;
    let plan = json!({"id": "s", "type": "gbrain_call", "brain": "server", "operation": "plan_maintenance",
        "arguments": {"phase": "synthesize"}});
    site.start("r1");
    site.start("r2");
    // A workflow of the brain it is not enabled for works for the other one.
    let planned = output(&site.node("t-p", plan.clone()), "r1", due(1)).await;
    assert_eq!((&planned["brain"], &planned["result"]["items"][0]["item_id"]), (&json!("t-sc"), &json!("i1")));
    // Somebody starts it by hand meanwhile, after a restart.
    let second = output(&site.node("t-p", plan.clone()), "r2", json!({})).await;
    assert!(reason(&second).contains("another run is working on 'synthesize'"), "{second:?}");
    let next = json!({"id": "s", "type": "gbrain_next_item", "items": "{plan.result.items}"});
    let next = crate::testing::build(&BrainNextItemStep, next, json!([])).unwrap();
    let item = done(next.run(context(json!({"plan": second}))).await);
    assert_eq!(item["s"], Value::Null, "nothing to work on");
    // The first one submits with the brain that planned.
    let submit = json!({"id": "s", "type": "gbrain_call", "brain": "{plan.brain}",
        "operation": "submit_maintenance_result", "arguments": {"phase": "synthesize", "item_id": "i1"}});
    let submitted = output(&site.node("t-p", submit), "r1", json!({"plan": planned})).await;
    assert_eq!((&submitted["brain"], &submitted["result"]["ok"]), (&json!("t-sc"), &json!(true)));
    // It dies without a word; its turn dies with it.
    site.end("r1");
    assert_eq!(output(&site.node("t-p", plan), "r2", json!({})).await["brain"], "t-sc");
    assert_eq!(payers(&fake), ["key-sc"]);
}

#[tokio::test]
async fn an_event_waits_for_the_run_that_may_have_missed_it() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    site.enable("sync", &["t-p", "t-sc"]).await;
    site.start("r1");
    site.start("r2");
    // r1 waits for gbrain's own lock and keeps its turn meanwhile.
    *fake.state.busy.lock().unwrap() = 1;
    let node = site.node("t-p", json!({"id": "s", "type": "gbrain_maintenance", "phase": "sync"}));
    let at =
        |run: &str, state: Value, scratch: Option<Value>| NodeContext { run_id: run.into(), scratch, ..context(state) };
    let Ok(NodeOutcome::Again { scratch: first, .. }) = node.run(at("r1", due(1), None)).await else { panic!() };
    reason(&site.phase("t-sc", "r3", "sync", due(2)).await);
    let Ok(NodeOutcome::Again { scratch, .. }) = node.run(at("r2", event("e1"), None)).await else { panic!() };
    assert_eq!(scratch, json!({"turn_waits": 1}));
    let given_up = done(node.run(at("r2", event("e1"), Some(json!({"turn_waits": 120})))).await);
    assert_eq!(given_up["s"]["skipped"], true);
    assert_eq!(done(node.run(at("r1", due(1), Some(first))).await)["s"]["done"], true);
    assert_eq!(done(node.run(at("r2", event("e1"), Some(scratch))).await)["s"]["done"], true);
}

#[tokio::test]
async fn a_run_that_died_at_a_phase_does_not_hold_it() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    site.enable("sync", &["t-p", "t-sc"]).await;
    site.start("r1");
    *fake.state.busy.lock().unwrap() = 1;
    let node = site.node("t-p", json!({"id": "s", "type": "gbrain_maintenance", "phase": "sync"}));
    let held = node.run(NodeContext { run_id: "r1".into(), ..context(due(1)) }).await;
    assert!(matches!(held, Ok(NodeOutcome::Again { .. })));
    // Neither a restart nor the time it began changes anything while it lives.
    reason(&site.phase("t-sc", "r2", "sync", due(2)).await);
    site.end("r1");
    assert_eq!(site.phase("t-sc", "r2", "sync", due(2)).await["done"], true);
}

#[tokio::test]
async fn brain_server_is_for_server_wide_phases_only() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    let step = |phase: &str| {
        json!({"id": "s", "type": "gbrain_maintenance", "brain": "server", "phase": phase,
        "ignore_errors": true})
    };
    let nobody = output(&site.node("t-p", step("sync")), "r1", json!({})).await;
    assert!(reason(&nobody).contains("'sync' is enabled for no brain of this gbrain server"), "{nobody:?}");
    let Ok(NodeOutcome::SoftFailed { error, .. }) = site.node("t-p", step("extract")).run(context(json!({}))).await
    else {
        panic!()
    };
    assert!(error.contains("server-wide phases"), "{error}");
    // Its own brain comes first when both are allowed.
    site.enable("sync", &["t-p", "t-sc"]).await;
    for team in ["t-sc", "t-p"] {
        assert_eq!(output(&site.node(team, step("sync")), "r1", json!({})).await["brain"], team);
    }
}

#[tokio::test]
async fn an_upgrade_keeps_running_what_was_switched_on() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    let run = |phase: &str| json!({"id": phase, "type": "gbrain_maintenance", "phase": phase});
    let off = WorkflowDefinition { enabled: false, ..of_team("t-p", "off", json!([run("purge")])) };
    for workflow in [
        of_team("t-sc", "daily", json!([run("sync"), run("extract"), run("purge")])),
        of_team(
            "t-sc",
            "dream",
            json!([{"id": "plan", "type": "gbrain_call", "operation": "plan_maintenance",
            "arguments": {"phase": "drift"}}]),
        ),
        of_team("t-p", "on-change", json!([run("sync"), run("embed")])),
        off,
    ] {
        site.workflows.put(&workflow).await.unwrap();
    }
    site.jobs().settle().await.unwrap();
    let enabled = |view: Value| -> BTreeMap<String, Value> {
        let jobs = view["jobs"].as_array().unwrap().iter();
        jobs.map(|job| (job["key"].as_str().unwrap().to_owned(), job["brains"].clone())).collect()
    };
    let upgraded = enabled(json!(site.jobs().describe().await.unwrap()));
    for (job, brains) in [
        ("sync", json!(["t-p", "t-sc"])),
        ("maintenance", json!(["t-sc"])),
        ("drift", json!(["t-sc"])),
        ("embed", json!(["t-p"])),
        ("synthesize", json!([])),
    ] {
        assert_eq!(upgraded[job], brains, "{job}");
    }
    // Decided once: switching a workflow on later enables nothing.
    site.workflows.put(&of_team("t-p", "off", json!([run("purge")]))).await.unwrap();
    site.jobs().settle().await.unwrap();
    assert_eq!(enabled(json!(site.jobs().describe().await.unwrap())), upgraded);
}

#[tokio::test]
async fn the_setting_names_brains_it_does_not_know() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    let request = |brains: Value| serde_json::from_value::<ServerJobRequest>(json!({ "brains": brains })).unwrap();
    let refused = site.jobs().enable("sync", &request(json!(["t-p", "nope", "global"])), None).await;
    let message = "unknown brains: nope, global (configured: t-p, t-sc)";
    assert_eq!(refused, Err(Error::BadRequest(message.into())));
    let unknown = site.jobs().enable("extract", &request(json!([])), None).await;
    assert_eq!(unknown, Err(Error::NotFound("gbrain has no server-wide job 'extract'".into())));

    site.enable("sync", &["t-sc"]).await;
    site.enable("sync", &["t-p"]).await;
    let view = json!(site.jobs().describe().await.unwrap());
    assert_eq!((&view["jobs"][0]["key"], &view["jobs"][0]["brains"]), (&json!("sync"), &json!(["t-p"])));
    assert_eq!(view["jobs"].as_array().unwrap().len(), 8);
    let brains = json!([{"id": "t-p", "name": "Personal"}, {"id": "t-sc", "name": "Supply"}]);
    assert_eq!((view["servers"].as_array().unwrap().len(), &view["servers"][0]["brains"]), (1, &brains));
}

#[tokio::test]
async fn a_server_wide_trigger_reads_the_outbox_as_an_enabled_brain() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    let steps = json!([
        {"id": "e", "type": "gbrain_events", "brain": "server", "start_from": "earliest"},
        {"id": "embed", "type": "gbrain_maintenance", "brain": "server", "phase": "embed"},
    ]);
    let workflow = of_team("t-p", "wf", steps);
    assert_eq!(first_server_phase(&workflow), Some("embed"));
    site.workflows.put(&workflow).await.unwrap();
    fake.add_event("embed_backlog");
    let starter = Arc::new(Starter::default());
    let poll = || {
        let events = BrainEvents::new(site.jobs(), site.workflows.clone(), starter.clone(), site.values.clone());
        async move { PollEventsJob::new(Arc::new(events)).run(Object::new()).await.unwrap() }
    };
    assert_eq!(poll().await, json!({"triggers": 1, "polled": 0, "started": 0, "errors": 0}));
    site.enable("embed", &["t-sc"]).await;
    assert_eq!(poll().await["started"], 1);
    assert_eq!(starter.requests()[0].state["trigger_info"]["brain"], "t-sc");
}

thread_local! {
    static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Writes to the log of its thread, which is that of one test.
struct Log;

impl std::io::Write for Log {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        LOG.with_borrow_mut(|log| log.write(line))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Keep what is logged from now on. For the whole process: with a subscriber
/// for one thread, others that log the same first switch the message off.
fn listen() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing_subscriber::fmt().with_ansi(false).with_writer(|| Log).init();
        tracing::callsite::rebuild_interest_cache();
    });
}

fn logged(about: &str) -> Vec<String> {
    let log = LOG.with_borrow(|log| String::from_utf8(log.clone()).unwrap());
    log.lines().filter(|line| line.contains(about)).map(str::to_owned).collect()
}

/// Supply is configured in the UI, on the server of Personal.
async fn with_override(fake: &Fake) -> Site {
    let mut site = Site::on(fake);
    let supply = site.brains.remove("t-sc").unwrap();
    let update = json!({"url": supply.url, "api_key": {"value": "sk-unit-test-sc"}});
    site.jobs().brains().team("t-sc").await.save(&request(update), None).await.unwrap();
    site
}

async fn enabled_for(jobs: &ServerJobs, key: &str) -> Value {
    let view = json!(jobs.describe().await.unwrap());
    let job = view["jobs"].as_array().unwrap().iter().find(|job| job["key"] == key).unwrap();
    job["brains"].clone()
}

#[tokio::test]
async fn nothing_is_decided_while_a_brain_cannot_be_used() {
    let fake = Fake::start().await;
    let site = with_override(&fake).await;
    listen();
    // Personal looks alone on its server.
    site.jobs_reaching(&[]).settle().await.unwrap();
    assert_eq!(site.values.keys("gbrain_jobs").await.unwrap(), Vec::<String>::new());
    let waits = logged("is decided once they can");
    assert!(waits.len() == 1 && waits[0].contains("t-sc") && !waits[0].contains("sk-unit-test"), "{waits:?}");
    site.jobs().settle().await.unwrap();
    assert_eq!(enabled_for(&site.jobs(), "sync").await, json!([]));
}

#[tokio::test]
async fn a_list_of_brains_also_counts_for_those_that_cannot_be_used() {
    let fake = Fake::start().await;
    let site = with_override(&fake).await;
    site.enable("sync", &["t-p", "t-sc"]).await;
    site.enable("embed", &["t-sc"]).await;
    let removed = json!({"enabled": true});
    for key in ["t-gone:sync", "t-gone:embed"] {
        site.values.set("gbrain_jobs", key, removed.clone(), None).await.unwrap();
    }
    let enable = |brains: &[&str]| {
        let request = ServerJobRequest { brains: brains.iter().map(|b| (*b).to_owned()).collect() };
        let jobs = site.jobs_reaching(&[]);
        async move { jobs.enable("sync", &request, None).await }
    };
    // Known although it cannot be used, and shown as what it is enabled for.
    enable(&["t-sc"]).await.unwrap();
    assert_eq!(enabled_for(&site.jobs_reaching(&[]), "sync").await, json!(["t-sc"]));
    assert!(matches!(enable(&["t-gone"]).await, Err(Error::BadRequest(_))));
    enable(&["t-p"]).await.unwrap();
    assert_eq!(enabled_for(&site.jobs(), "sync").await, json!(["t-p"]));
    let stored = |key: &'static str| site.values.get("gbrain_jobs", key);
    assert_eq!(stored("t-gone:sync").await.unwrap().unwrap()["enabled"], false);
    // Other jobs are left alone.
    assert_eq!(stored("t-gone:embed").await.unwrap().unwrap(), removed);
    assert_eq!(enabled_for(&site.jobs(), "embed").await, json!(["t-sc"]));
}

#[tokio::test]
async fn a_brain_without_jobs_is_named_in_the_log_once() {
    let fake = Fake::start().await;
    let site = Site::on(&fake);
    let sync = json!([{"id": "s", "type": "gbrain_maintenance", "phase": "sync"}]);
    site.workflows.put(&of_team("t-p", "wf", sync)).await.unwrap();
    listen();
    for _ in 0..2 {
        site.jobs().settle().await.unwrap();
    }
    // Personal keeps the job it has a workflow for.
    let lines = logged("shares its server");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("t-sc") && lines[0].contains("/integrations/gbrain/server-jobs/{job}"), "{lines:?}");
    assert!(!lines[0].contains("key-"), "{lines:?}");
}
