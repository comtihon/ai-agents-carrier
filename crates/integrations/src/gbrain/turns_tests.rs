//! Turns and served times when a run fails, waits or is stopped.

use std::panic::{resume_unwind, AssertUnwindSafe};
use std::sync::Arc;

use carrier_core::ports::{MaintenanceJob, Repository};
use carrier_core::{json, Object, Value};
use carrier_graph::{NodeContext, NodeError, NodeOutcome};
use carrier_store::Store;
use futures::FutureExt;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::jobs_tests::{due, event, of_team, output, reason, Site};
use super::tests::Fake;
use super::turns::occasion;
use super::*;
use crate::testing::{context, done, fatal, Starter};

fn sync() -> Value {
    json!({"id": "s", "type": "gbrain_maintenance", "phase": "sync"})
}

fn at(run: &str, state: Value, scratch: Option<Value>) -> NodeContext {
    NodeContext { run_id: run.into(), scratch, ..context(state) }
}

fn revoke_personal(fake: &Fake) {
    *fake.state.accepts.lock().unwrap() = vec!["key-sc".into()];
}

async fn both_enabled(fake: &Fake) -> Site {
    let site = Site::on(fake);
    for job in ["sync", "synthesize"] {
        site.enable(job, &["t-p", "t-sc"]).await;
    }
    site
}

#[tokio::test]
async fn a_run_that_could_do_nothing_leaves_its_time_to_others() {
    let fake = Fake::start().await;
    let site = both_enabled(&fake).await;
    revoke_personal(&fake);
    let personal = site.node("t-p", sync());
    assert!(fatal(personal.run(at("r1", due(1), None)).await).contains("refused the credential"));
    assert_eq!(site.phase("t-sc", "r2", "sync", due(1)).await["brain"], "t-sc");
    // Now it is served, also for a retry of the first run.
    reason(&output(&personal, "r1", due(1)).await);

    let plan = json!({"id": "s", "type": "gbrain_call", "operation": "plan_maintenance",
        "arguments": {"phase": "synthesize"}});
    site.start("r3");
    fatal(site.node("t-p", plan.clone()).run(at("r3", due(1), None)).await);
    site.end("r3");
    assert_eq!(output(&site.node("t-sc", plan), "r4", due(1)).await["brain"], "t-sc");

    // After waiting for gbrain's lock, too.
    fake.state.accepts.lock().unwrap().clear();
    *fake.state.busy.lock().unwrap() = 1;
    let Ok(NodeOutcome::Again { scratch, .. }) = personal.run(at("r5", due(2), None)).await else { panic!() };
    revoke_personal(&fake);
    fatal(personal.run(at("r5", due(2), Some(scratch))).await);
    assert_eq!(site.phase("t-sc", "r6", "sync", due(2)).await["done"], true);
}

#[tokio::test]
async fn a_run_that_did_part_of_the_work_keeps_its_time() {
    let fake = Fake::start().await;
    let site = both_enabled(&fake).await;
    // One of three batches, then a retry that fails at once.
    let mut one = sync();
    one["max_batches"] = json!(1);
    assert_eq!(output(&site.node("t-p", one), "r1", due(1)).await["batches"], 1);
    let personal = site.node("t-p", sync());
    revoke_personal(&fake);
    fatal(personal.run(at("r1", due(1), None)).await);
    assert!(reason(&site.phase("t-sc", "r2", "sync", due(1)).await).starts_with("run r1 already has"));

    // What was done since the scratch was written is not known.
    for (day, change) in [(2, "batches"), (3, "recovered"), (4, "attempt")] {
        fake.state.accepts.lock().unwrap().clear();
        *fake.state.busy.lock().unwrap() = 1;
        let Ok(NodeOutcome::Again { mut scratch, .. }) = personal.run(at("r3", due(day), None)).await else { panic!() };
        if change == "batches" {
            scratch["outcome"]["batches"] = json!(1);
        }
        revoke_personal(&fake);
        let again = NodeContext {
            recovered: change == "recovered",
            attempt: if change == "attempt" { 2 } else { 1 },
            ..at("r3", due(day), Some(scratch))
        };
        fatal(personal.run(again).await);
        reason(&site.phase("t-sc", "r4", "sync", due(day)).await);
    }
    // The run itself may be tried again.
    fake.state.accepts.lock().unwrap().clear();
    assert_eq!(output(&personal, "r3", due(2)).await["done"], true);
}

#[tokio::test]
async fn a_batch_nobody_knows_the_end_of_counts_as_work() {
    let (fake, gateway) = (Fake::start().await, MockServer::start().await);
    Mock::given(wiremock::matchers::any()).respond_with(ResponseTemplate::new(504)).mount(&gateway).await;
    let behind = |key: &str| BrainDeployment { url: format!("{}/mcp", gateway.uri()), ..fake.deployment(key) };
    let site = Site::new(behind("key-p"), behind("key-sc"));
    site.enable("sync", &["t-p", "t-sc"]).await;
    let lost = site.node("t-p", sync()).run(at("r1", due(1), None)).await;
    assert!(matches!(lost, Err(NodeError::Transient(_))), "{lost:?}");
    reason(&site.phase("t-sc", "r2", "sync", due(1)).await);
}

#[tokio::test]
async fn a_step_that_may_not_go_on_gives_its_turn_back() {
    let fake = Fake::start().await;
    let site = both_enabled(&fake).await;
    ["r1", "r2", "r3"].into_iter().for_each(|run| site.start(run));
    let wait = |team: &'static str, run: &'static str, day: u32| {
        *fake.state.busy.lock().unwrap() = 1;
        let node = site.node(team, sync());
        async move {
            let Ok(NodeOutcome::Again { scratch, .. }) = node.run(at(run, due(day), None)).await else { panic!() };
            scratch
        }
    };
    let scratch = wait("t-p", "r1", 1).await;
    site.enable("sync", &["t-sc"]).await;
    let stopped = |scratch: Value| {
        let node = site.node("t-p", sync());
        async move { done(node.run(at("r1", due(1), Some(scratch))).await) }
    };
    assert_eq!(stopped(scratch.clone()).await["s"]["skipped"], true);
    // Run r1 goes on with other steps; neither its turn nor its time is left.
    assert_eq!(site.phase("t-sc", "r2", "sync", due(1)).await["done"], true);
    // It never ends the turn of another run.
    wait("t-sc", "r3", 2).await;
    stopped(scratch).await;
    let busy = site.phase("t-sc", "r2", "sync", due(3)).await;
    assert!(reason(&busy).contains("another run is working on 'sync'"), "{busy:?}");
}

#[tokio::test]
async fn events_are_told_apart_by_what_their_run_was_started_for() {
    let fake = Fake::start().await;
    let site = both_enabled(&fake).await;
    let trigger = json!({"id": "e", "type": "gbrain_events", "start_from": "earliest"});
    site.workflows.put(&of_team("t-p", "wf", json!([trigger, sync()]))).await.unwrap();
    *fake.state.events.lock().unwrap() = ["k1", "k2"]
        .map(|key| json!({"cursor": format!("c-{key}"), "type": "source_changed", "idempotency_key": key}))
        .into();
    let starter = Arc::new(Starter::default());
    let events = BrainEvents::new(site.jobs(), site.workflows.clone(), starter.clone(), site.values.clone());
    PollEventsJob::new(Arc::new(events)).run(Object::new()).await.unwrap();
    let states: Vec<Value> = starter.requests().into_iter().map(|run| Value::Object(run.state)).collect();
    assert_eq!(states.len(), 2);
    for (run, state) in ["r1", "r2"].into_iter().zip(&states) {
        assert_eq!(site.phase("t-p", run, "sync", state.clone()).await["done"], true, "{run}");
    }
    reason(&site.phase("t-sc", "r3", "sync", states[0].clone()).await);

    let of = |state: Value| occasion(state.as_object().unwrap(), |_| None);
    assert_eq!(of(event("e1")).as_deref(), Some("event e1"), "started by an earlier version");
    assert_eq!(of(json!({"trigger_info": {"source": "gbrain", "event_id": null}})), None);
}

/// Turn and mark in the database replicas share.
#[tokio::test(flavor = "multi_thread")]
async fn mongodb_keeps_turns_and_served_times() {
    let Ok(uri) = std::env::var("CARRIER_TEST_MONGO_URI") else {
        let required = std::env::var("CARRIER_REQUIRE_MONGO").as_deref() == Ok("1");
        assert!(!required, "CARRIER_REQUIRE_MONGO is set but CARRIER_TEST_MONGO_URI is not");
        eprintln!("skipped: CARRIER_TEST_MONGO_URI is not set");
        return;
    };
    let name = format!("carrier_test_{}", uuid::Uuid::new_v4().simple());
    let store = Store::mongo(&uri, &name).await.unwrap();
    store.ensure_indexes().await.unwrap();
    let test = async {
        let fake = Fake::start().await;
        let mut site = Site::on(&fake);
        (site.values, site.leases) = (store.key_values(), store.leases());
        site.enable("sync", &["t-p", "t-sc"]).await;
        ["r1", "r2"].into_iter().for_each(|run| site.start(run));
        *fake.state.busy.lock().unwrap() = 1;
        let personal = site.node("t-p", sync());
        let Ok(NodeOutcome::Again { scratch, .. }) = personal.run(at("r1", due(1), None)).await else { panic!() };
        let (key, mark) = (scratch["turn"]["key"].as_str().unwrap(), scratch["turn"]["served"].as_str().unwrap());
        assert_eq!(site.leases.inspect(key).await.unwrap().0[0].holder, "r1/step");
        assert_eq!(site.values.get("gbrain_job_runs", mark).await.unwrap(), Some(json!({"run": "r1"})));
        assert!(reason(&site.phase("t-sc", "r2", "sync", due(2)).await).contains("another run is working"));

        revoke_personal(&fake);
        fatal(personal.run(at("r1", due(1), Some(scratch.clone()))).await);
        assert!(site.leases.inspect(key).await.unwrap().0.is_empty());
        assert_eq!(site.values.get("gbrain_job_runs", mark).await.unwrap(), None);
        assert_eq!(site.phase("t-sc", "r2", "sync", due(1)).await["done"], true);
        assert!(reason(&output(&personal, "r1", due(1)).await).starts_with("run r2 already has"));
    };
    let result = AssertUnwindSafe(test).catch_unwind().await;
    mongodb::Client::with_uri_str(&uri).await.unwrap().database(&name).drop().await.unwrap();
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}
