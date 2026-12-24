use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{RunStatus, WorkflowDefinition};
use carrier_core::ports::{KeyValueStore, LeaseStore, RunFilter, RunStarter, RunStore, StartRun};
use carrier_core::{json, Error, Result, Value};
use carrier_workflow::scheduler::schedules_of;
use carrier_workflow::{Scheduler, SchedulerConfig, SchedulerDeps};
use chrono::{DateTime, Utc};

use crate::support::{workflow, World};

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

fn scheduler_with(world: &World, name: &str, starter: Arc<dyn RunStarter>) -> Scheduler {
    let deps = SchedulerDeps {
        workflows: Arc::new(world.store.repository::<WorkflowDefinition>()),
        runs: Arc::new(world.store.runs()),
        leases: Arc::new(world.store.leases()),
        values: Arc::new(world.store.key_values()),
        starter,
    };
    Scheduler::new(deps, SchedulerConfig::new(name))
}

fn scheduler(world: &World, name: &str) -> Scheduler {
    scheduler_with(world, name, Arc::new(world.runs.clone()))
}

/// Workflow `wf`, hourly unless `cron` says otherwise.
fn definition(cron: Value, after: Value) -> Value {
    let mut trigger = json!({"id": "t", "type": "cron", "schedule": "0 * * * *"});
    trigger.as_object_mut().unwrap().extend(cron.as_object().unwrap().clone());
    json!({"id": "wf", "steps": [trigger, after]})
}

async fn hourly(world: &World, cron: Value) {
    world.save(definition(cron, json!({"id": "a", "type": "work"}))).await;
}

async fn plan(world: &World) -> Value {
    world.store.key_values().get("schedules", "cron:wf:t").await.unwrap().unwrap()
}

#[test]
fn local_times_follow_daylight_saving() {
    let schedule = |cron: Value| {
        let mut step = json!({"id": "trigger", "type": "cron", "schedule": "0 9 * * *"});
        step.as_object_mut().unwrap().extend(cron.as_object().unwrap().clone());
        schedules_of(&workflow(json!({"id": "csm", "steps": [step]}))).unwrap().remove(0)
    };
    let cases = [
        (json!({"timezone": "Europe/Berlin"}), "2026-01-15T00:00:00Z", "2026-01-15T08:00:00Z"),
        (json!({"timezone": "Europe/Berlin"}), "2026-07-15T00:00:00Z", "2026-07-15T07:00:00Z"),
        (json!({"timezone": "Europe/Berlin"}), "2026-03-28T09:00:00Z", "2026-03-29T07:00:00Z"),
        (json!({}), "2026-07-15T00:00:00Z", "2026-07-15T09:00:00Z"),
        (json!({"timezone": "Mars/Olympus"}), "2026-07-15T00:00:00Z", "2026-07-15T09:00:00Z"),
        // Friday to Monday.
        (json!({"schedule": "0 9 * * 1-5"}), "2026-07-17T10:00:00Z", "2026-07-20T09:00:00Z"),
        (json!({"schedule": null, "every": "15s"}), "2026-07-15T00:00:00Z", "2026-07-15T00:00:15Z"),
        (json!({"schedule": "", "every": 90}), "2026-07-15T00:00:00Z", "2026-07-15T00:01:30Z"),
    ];
    for (cron, after, next) in cases {
        let schedule = schedule(cron.clone());
        assert_eq!(schedule.id(), "cron:csm:trigger");
        assert_eq!(schedule.timing.next_after(at(after)), Some(at(next)), "{cron}");
    }
    let request = schedule(json!({"request_template": "Report {date} {other}"})).request(at("2026-07-15T10:00:00Z"));
    assert_eq!(request, "Report 2026-07-15 {other}");
}

#[test]
fn a_trigger_without_times_has_no_schedule_and_a_wrong_one_is_refused() {
    let of = |cron: Value| schedules_of(&workflow(definition(cron, json!({"id": "a", "type": "work"}))));
    for none in [json!({"schedule": ""}), json!({"schedule": null})] {
        assert!(of(none).unwrap().is_empty());
    }
    for bad in [json!({"every": "5m"}), json!({"schedule": "61 * * * *"}), json!({"schedule": null, "every": "0.2s"})] {
        assert!(matches!(of(bad.clone()), Err(Error::Invalid(_))), "{bad}");
    }
}

#[tokio::test]
async fn a_due_time_starts_one_run_whichever_replicas_poll() {
    let world = World::new();
    hourly(&world, json!({"request_template": "Hourly {date}"})).await;
    let (a, b) = (scheduler(&world, "a"), scheduler(&world, "b"));
    let start = at("2026-07-15T09:30:00Z");
    assert!(a.tick(start).await.unwrap().is_empty() && b.tick(start).await.unwrap().is_empty());
    let due = at("2026-07-15T10:00:02Z");
    let (first, second) = tokio::join!(a.tick(due), b.tick(due));
    let started = [first.unwrap(), second.unwrap()].concat();
    assert_eq!(started.len(), 1);
    assert!(a.tick(due).await.unwrap().is_empty() && b.tick(due).await.unwrap().is_empty());

    let run = world.settled(&started[0]).await;
    assert_eq!((run.status, run.user_request.as_str()), (RunStatus::Completed, "Hourly 2026-07-15"));
    assert_eq!(run.trigger_message_id.as_deref(), Some("cron:wf:t:2026-07-15T10:00:00+00:00"));
    let info = json!({"triggered_at": "2026-07-15T10:00:02+00:00", "type": "cron",
                      "scheduled_at": "2026-07-15T10:00:00+00:00", "step_id": "t"});
    assert_eq!(run.state["trigger_info"], info);
    assert_eq!(b.tick(at("2026-07-15T11:00:00Z")).await.unwrap().len(), 1);
}

#[tokio::test]
async fn missed_times_collapse_into_the_latest() {
    let noon = at("2026-07-15T12:40:00Z");
    let cases = [
        (json!({}), None),
        (json!({"misfire": "catch_up_once"}), Some("cron:wf:t:2026-07-15T12:00:00+00:00")),
        (json!({"misfire_grace_s": 3600}), Some("cron:wf:t:2026-07-15T12:00:00+00:00")),
    ];
    for (cron, expected) in cases {
        let world = World::new();
        hourly(&world, cron).await;
        let scheduler = scheduler(&world, "a");
        scheduler.tick(at("2026-07-15T09:30:00Z")).await.unwrap();
        let started = scheduler.tick(noon).await.unwrap();
        let keys: Vec<_> = match started.first() {
            Some(id) => vec![world.settled(id).await.trigger_message_id.unwrap()],
            None => Vec::new(),
        };
        assert_eq!(keys.first().map(String::as_str), expected);
        if expected.is_none() {
            assert_eq!(plan(&world).await["last_result"], "skipped: misfire");
        }
        assert!(scheduler.tick(noon).await.unwrap().is_empty());
        assert_eq!(scheduler.tick(at("2026-07-15T13:00:00Z")).await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_schedule_that_was_off_or_retimed_catches_nothing_up() {
    let world = World::new();
    hourly(&world, json!({"misfire": "catch_up_once"})).await;
    let scheduler = scheduler(&world, "a");
    scheduler.tick(at("2026-07-15T09:30:00Z")).await.unwrap();

    let mut off = definition(json!({"misfire": "catch_up_once"}), json!({"id": "a", "type": "work"}));
    off["enabled"] = json!(false);
    world.save(off).await;
    scheduler.workflows_changed();
    assert!(scheduler.tick(at("2026-07-15T10:00:00Z")).await.unwrap().is_empty());
    assert!(world.store.key_values().keys("schedules").await.unwrap().is_empty());

    hourly(&world, json!({"misfire": "catch_up_once"})).await;
    scheduler.workflows_changed();
    assert!(scheduler.tick(at("2026-07-15T12:30:00Z")).await.unwrap().is_empty());
    hourly(&world, json!({"schedule": "45 * * * *"})).await;
    scheduler.workflows_changed();
    assert!(scheduler.tick(at("2026-07-15T13:10:00Z")).await.unwrap().is_empty());
    assert_eq!(scheduler.tick(at("2026-07-15T13:45:00Z")).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_time_is_skipped_while_an_earlier_run_waits() {
    for (max_pending, second) in [(json!(1), 0), (json!(0), 1)] {
        let world = World::new();
        let waits = json!({"id": "ok", "type": "human_approval"});
        world.save(definition(json!({"max_pending": max_pending}), waits)).await;
        let scheduler = scheduler(&world, "a");
        scheduler.tick(at("2026-07-15T09:30:00Z")).await.unwrap();
        assert_eq!(scheduler.tick(at("2026-07-15T10:00:00Z")).await.unwrap().len(), 1);
        world.runs.idle().await;
        assert_eq!(scheduler.tick(at("2026-07-15T11:00:00Z")).await.unwrap().len(), second);
        if second == 0 {
            assert_eq!(plan(&world).await["last_result"], "skipped: 1 earlier run(s) still running or waiting");
        }
        world.runs.idle().await;
    }
}

/// Fails with the given errors, then starts runs.
struct Flaky {
    errors: Mutex<Vec<Error>>,
    then: Arc<dyn RunStarter>,
}

#[async_trait]
impl RunStarter for Flaky {
    async fn start(&self, request: StartRun) -> Result<String> {
        let error = self.errors.lock().unwrap().pop();
        match error {
            Some(error) => Err(error),
            None => self.then.start(request).await,
        }
    }
}

#[tokio::test]
async fn a_fire_that_did_not_finish_is_repeated_but_not_for_ever() {
    let unavailable = || Error::Unavailable("database".into());
    for (failures, runs, last) in [(1, 1, "started run"), (3, 0, "abandoned: fire claimed 3 times")] {
        let world = World::new();
        hourly(&world, json!({})).await;
        let errors = Mutex::new((0..failures).map(|_| unavailable()).collect());
        let starter = Arc::new(Flaky { errors, then: Arc::new(world.runs.clone()) });
        let dying = scheduler_with(&world, "a", starter.clone());
        let peer = scheduler_with(&world, "b", starter);
        dying.tick(at("2026-07-15T09:59:00Z")).await.unwrap();
        for second in ["00", "05", "10", "15"] {
            let now = at(&format!("2026-07-15T10:00:{second}Z"));
            dying.tick(now).await.unwrap();
        }
        peer.tick(at("2026-07-15T10:00:20Z")).await.unwrap();
        world.runs.idle().await;
        let (_, total) = world.store.runs().list(&RunFilter::default()).await.unwrap();
        assert_eq!(total, runs);
        let result = plan(&world).await["last_result"].as_str().unwrap().to_owned();
        assert!(result.starts_with(last), "{result}");
    }

    let world = World::new();
    hourly(&world, json!({})).await;
    let errors = Mutex::new(vec![Error::Invalid("broken".into())]);
    let scheduler = scheduler_with(&world, "a", Arc::new(Flaky { errors, then: Arc::new(world.runs.clone()) }));
    scheduler.tick(at("2026-07-15T09:59:00Z")).await.unwrap();
    assert!(scheduler.tick(at("2026-07-15T10:00:00Z")).await.unwrap().is_empty());
    assert!(plan(&world).await["last_result"].as_str().unwrap().starts_with("error: "));
    assert_eq!(scheduler.tick(at("2026-07-15T11:00:00Z")).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_schedule_can_be_made_due_at_once() {
    let world = World::new();
    hourly(&world, json!({"schedule": "0 0 1 1 *"})).await;
    let scheduler = scheduler(&world, "a");
    scheduler.tick(Utc::now()).await.unwrap();
    assert!(!scheduler.fire_soon("wf", "nope").await.unwrap());
    assert!(scheduler.fire_soon("wf", "t").await.unwrap());
    assert_eq!(scheduler.tick(Utc::now()).await.unwrap().len(), 1);
    assert!(scheduler.tick(Utc::now()).await.unwrap().is_empty());
}

/// Notes how long the claim on the fire that starts a run still lasts.
struct ClaimWatch {
    leases: Arc<dyn LeaseStore>,
    left: Mutex<Vec<i64>>,
}

#[async_trait]
impl RunStarter for ClaimWatch {
    async fn start(&self, _: StartRun) -> Result<String> {
        let (held, _) = self.leases.inspect("schedule:cron:wf:t").await?;
        let left = held.iter().map(|lease| (lease.expires_at - Utc::now()).num_seconds());
        self.left.lock().unwrap().extend(left);
        Ok("r".into())
    }
}

#[tokio::test]
async fn a_claim_lasts_as_long_as_the_deployment_says() {
    let world = World::new();
    hourly(&world, json!({})).await;
    let leases: Arc<dyn LeaseStore> = Arc::new(world.store.leases());
    let watch = Arc::new(ClaimWatch { leases: Arc::clone(&leases), left: Mutex::default() });
    let deps = SchedulerDeps {
        workflows: Arc::new(world.store.repository::<WorkflowDefinition>()),
        runs: Arc::new(world.store.runs()),
        leases,
        values: Arc::new(world.store.key_values()),
        starter: Arc::clone(&watch) as _,
    };
    let config = SchedulerConfig { claim_ttl: Duration::from_secs(1000), ..SchedulerConfig::new("one") };
    let scheduler = Scheduler::new(deps, config);
    scheduler.tick(at("2026-07-15T09:30:00Z")).await.unwrap();
    scheduler.tick(at("2026-07-15T10:00:00Z")).await.unwrap();
    let left = watch.left.lock().unwrap().clone();
    assert!(matches!(left[..], [990..=1000]), "{left:?}");
}
