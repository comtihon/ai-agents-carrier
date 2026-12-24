//! Waiting for the quota of runtimes and of the model.

use carrier_agents::limits::{LimitKind, LimitPolicy, UsageLimit, RESUME_NOTE};
use carrier_agents::quota::Claim;
use carrier_core::model::{Run, RunStatus, StepStatus};
use carrier_core::{json, Error};
use carrier_dynamic::outcome::{JobOutcome, Spent};
use carrier_dynamic::record::JobStatus;
use chrono::{TimeDelta, Utc};

use crate::support::*;

fn limited(agent: &str) -> JobOutcome {
    let policy = LimitPolicy::default();
    let limit = UsageLimit::new(LimitKind::UsageLimit, "You've hit your usage limit", None, Utc::now(), &policy);
    JobOutcome { spent: Some(Spent { key: format!("agent:{agent}"), limit }), ..failed("You've hit your usage limit") }
}

/// Until `limited` jobs can go on at `ms` from now.
fn briefly(agent: &str, ms: i64) -> JobOutcome {
    let mut outcome = limited(agent);
    let at = Utc::now() + TimeDelta::milliseconds(ms);
    let spent = outcome.spent.as_mut().unwrap();
    (spent.limit.resets_at, spent.limit.resume_at) = (Some(at), at);
    outcome
}

fn parked(run: &Run, key: &str) {
    assert_eq!(
        (run.status, run.step_statuses[STEP]),
        (RunStatus::WaitingQuota, StepStatus::WaitingQuota),
        "{:?}",
        run.state.get("error")
    );
    let pause = run.pause.as_ref().unwrap();
    assert_eq!((pause.step_id.as_str(), pause.key.as_deref()), (STEP, Some(key)));
}

#[tokio::test]
async fn a_step_that_can_only_wait_for_quota_holds_nothing() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), check("other", &[]), code("late", &["other"])]));
    world.model.will(finish());
    world.workers.will("a", limited("coder"));
    let run = world.run(json!({"limits": {"max_retries": 0}})).await;
    parked(&run, "agent:coder");
    let pause = run.pause.clone().unwrap();
    assert!(pause.job_ids.contains(&"a".to_owned()) && pause.message.contains("usage limit"), "{pause:?}");
    // The other agent went on; what needs the same runtime did not start.
    assert_eq!((world.workers.ran("other"), world.workers.ran("late")), (1, 0));

    assert!(world.releases().resume_now("agent:coder").await.unwrap());
    let run = world.settled(&run.id).await;
    completed(&run);
    // No failure, no retry, and nobody was asked.
    assert_eq!((reasons(&run, "a"), world.model.asked()), (vec!["initial", "resume"], 2));
    assert!(world.workers.input("a", 2)["feedback"].as_str().unwrap().contains(RESUME_NOTE));
    let job = job_of(&run, "a");
    assert_eq!((job.resume_at, job.limit_since, job.limit_waits), (None, None, 0));
    assert!(record(&run).limited.is_empty() && run.pause.is_none());
    assert!(world.queue.list().await.unwrap().iter().all(|lock| lock.queue.is_empty() && lock.active.is_none()));
}

#[tokio::test]
async fn while_others_work_the_step_takes_its_turn_itself() {
    let world = World::new().await;
    world.workers.hold("other");
    world.model.will(add(&[code("a", &[]), check("other", &[])]));
    world.model.will(finish());
    world.workers.will("a", briefly("coder", 80));
    let id = world.start(json!({})).await;
    eventually("the pause is shown", || async { world.get(&id).await.pause.is_some() }).await;
    let run = world.get(&id).await;
    assert_eq!((run.status, run.pause.unwrap().job_ids), (RunStatus::Running, vec!["a".to_owned()]));
    world.started("a", 2).await;
    world.workers.release("other");
    let run = world.settled(&id).await;
    completed(&run);
    assert_eq!((reasons(&run, "a"), run.pause), (vec!["initial", "resume"], None));
}

#[tokio::test]
async fn fail_on_quota_fails_instead_of_waiting() {
    let world = World::new().await;
    world.workers.will("a", limited("coder"));
    let steps = json!([step(json!({"plan": [code("a", &[])]}))]);
    let id = world.start_all(steps.clone(), json!({"fail_on_quota": true})).await;
    let run = world.settled(&id).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(record(&run).error.unwrap().contains("fail_on_quota on"));
    // The runtime is known to be out of quota now: the next run does not try.
    let id = world.start_all(steps, json!({"fail_on_quota": true})).await;
    let run = world.settled(&id).await;
    assert_eq!((run.status, world.workers.ran("a")), (RunStatus::Failed, 1));
    assert_eq!(job_of(&run, "a").status, JobStatus::Cancelled);
}

#[tokio::test]
async fn the_model_has_a_queue_of_its_own() {
    let world = World::new().await;
    world.model.breaks(Error::Exhausted("credits are used up".into()));
    let run = world.run(json!({})).await;
    parked(&run, "llm:default");
    world.model.will(add(&[code("a", &[])]));
    world.model.will(finish());
    assert!(world.releases().resume_now("llm:default").await.unwrap());
    let run = world.settled(&run.id).await;
    completed(&run);
    assert_eq!(world.model.asked(), 3);

    let world = World::new().await;
    world.model.breaks(Error::Exhausted("credits are used up".into()));
    let id = world.start_all(json!([step(json!({}))]), json!({"fail_on_quota": true})).await;
    assert_eq!(world.settled(&id).await.status, RunStatus::Failed);
}

#[tokio::test]
async fn jobs_go_on_while_the_model_has_no_quota() {
    let world = World::new().await;
    world.workers.hold("slow");
    world.model.will(add(&[code("a", &[]), code("slow", &[]), check("test", &["slow"])]));
    world.model.breaks(Error::Exhausted("credits are used up".into()));
    world.workers.will("a", asks("which db?"));
    let id = world.start(json!({})).await;
    eventually("the model was asked", || async { world.model.asked() == 2 }).await;
    world.workers.release("slow");
    let run = world.settled(&id).await;
    parked(&run, "llm:default");
    assert_eq!((world.workers.ran("test"), world.model.asked()), (1, 2));
    world.model.will(act("answer", "a", "postgres"));
    world.model.will(finish());
    world.releases().resume_now("llm:default").await.unwrap();
    completed(&world.settled(&id).await);
}

#[tokio::test]
async fn an_attempt_goes_on_from_where_the_limit_stopped_it() {
    let world = World::new().await;
    world.workers.hold("a");
    world.workers.will("a", limited("coder"));
    let id = world.start(json!({"plan": [code("a", &[])]})).await;
    world.started("a", 1).await;
    let checkpoint = json!({"state._quota_checkpoint_a": {"session_id": "s-9"}});
    let child = world.workers.task("a", 1).run_id;
    world.store.runs().patch(&child, checkpoint.as_object().unwrap().clone()).await.unwrap();
    world.workers.release("a");
    parked(&world.settled(&id).await, "agent:coder");
    world.releases().resume_now("agent:coder").await.unwrap();
    completed(&world.settled(&id).await);
    assert_eq!(world.workers.task("a", 2).checkpoint, Some(json!({"session_id": "s-9"})));
}

#[tokio::test]
async fn a_limit_stops_every_run_on_the_same_runtime() {
    let world = World::new().await;
    world.workers.will("a", limited("coder"));
    let first = world.run(json!({"plan": [code("a", &[])], "limits": {"max_retries": 0}})).await;
    parked(&first, "agent:coder");
    // The next run does not even try there, while other runtimes work.
    let second = world.run(json!({"plan": [code("b", &[]), check("other", &[])]})).await;
    parked(&second, "agent:coder");
    assert_eq!(world.workers.order(), ["a", "other"]);
    assert!(world.releases().resume_now("agent:coder").await.unwrap());
    completed(&world.settled(&first.id).await);
    completed(&world.settled(&second.id).await);
    assert_eq!((world.workers.ran("a"), world.workers.ran("b"), world.model.asked()), (2, 1, 0));
}

#[tokio::test]
async fn a_job_waits_behind_the_runs_queued_for_its_runtime() {
    let world = World::new().await;
    let limit = limited("coder").spent.unwrap().limit;
    let first = Claim { key: "agent:coder", run_id: "first", step_id: "s", since: None, fail_on_quota: false };
    world.queue.hit(first, &limit).await.unwrap();
    let run = world.run(json!({"plan": [code("a", &[])]})).await;
    parked(&run, "agent:coder");
    assert!(world.workers.order().is_empty());
    let locks = world.queue.list().await.unwrap();
    let lock = locks.iter().find(|l| l.id == "agent:coder").unwrap();
    let queued: Vec<&str> = lock.queue.iter().map(|entry| entry.run_id.as_str()).collect();
    assert_eq!(queued, ["first", run.id.as_str()]);
}
