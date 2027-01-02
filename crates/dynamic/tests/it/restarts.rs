//! Processes that stop in the middle, retries and terminations.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, RunStatus, WorkflowDefinition};
use carrier_core::step::{BuildContext, StepType};
use carrier_core::{json, Value};
use carrier_dynamic::record::{AttemptStatus, JobStatus};
use carrier_graph::NodeContext;
use tokio_util::sync::CancellationToken;

use crate::database::{on_each_database, Database};
use crate::support::*;

on_each_database!(
    a_restart_repeats_nothing_that_finished,
    a_restart_at_a_gate_loses_no_result,
    a_job_that_ended_unseen_is_adopted,
    a_retry_repeats_only_what_failed,
    jobs_that_only_read_never_get_more,
    terminating_a_run_stops_its_jobs,
    a_step_whose_run_was_taken_replaces_no_agent,
    a_question_survives_a_restart,
    a_working_agent_is_taken_up_by_another_process,
    a_takeover_goes_on_with_running_jobs,
    a_job_of_a_dead_process_is_taken_up_once_its_lease_ends,
    two_processes_take_turns_with_one_plan,
    runs_whose_jobs_end_together_all_go_on,
);

async fn world(database: &Database, name: &str) -> World {
    let world = World::on(database.open().await, name);
    world.prepare().await;
    world
}

/// Stop the process of `world` and continue its runs in another one.
async fn restarted(world: &World, database: &Database) -> World {
    world.runs.shutdown(Duration::from_millis(50)).await;
    world.dynamic.shut_down().await;
    let peer = World::on(database.open().await, "b");
    peer.runs.take_over_abandoned().await.unwrap();
    peer
}

async fn a_restart_repeats_nothing_that_finished(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("b");
    let plan = json!([code("a", &[]), code("b", &["a"]), check("test", &["b"])]);
    let id = first.start(json!({"plan": plan})).await;
    first.started("b", 1).await;
    let second = restarted(&first, &database).await;
    let run = second.settled(&id).await;
    completed(&run);
    assert_eq!((first.workers.ran("a"), second.workers.order()), (1, vec!["b".into(), "test".into()]));
    assert_eq!(job_of(&run, "a").attempts.len(), 1);
}

async fn a_restart_at_a_gate_loses_no_result(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("slow");
    first.model.will(add(&[code("a", &[]), code("slow", &[]), code("lost", &["slow"])]));
    first.model.will(act("ask_human", "a", "Which customer?"));
    first.workers.will("a", asks("which?"));
    let id = first.start(json!({})).await;
    let run = first.settled(&id).await;
    assert_eq!(run.status, RunStatus::WaitingApproval);
    let child = first.workers.task("slow", 1).run_id;
    first.workers.release("slow");
    eventually("slow has ended", || async { first.get(&child).await.status == RunStatus::Completed }).await;

    let second = restarted(&first, &database).await;
    second.model.will(finish());
    let run = second.decide(&id, true, Decision { reason: Some("ACME".into()), ..Decision::default() }).await;
    completed(&run);
    assert_eq!((second.workers.ran("slow"), second.workers.ran("a"), second.workers.ran("lost")), (0, 1, 1));
}

async fn a_job_that_ended_unseen_is_adopted(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("a");
    let id = first.start(json!({"plan": [code("a", &[]), check("test", &["a"])]})).await;
    first.started("a", 1).await;
    first.runs.shutdown(Duration::from_millis(50)).await;
    first.dynamic.shut_down().await;
    // Another process saw its end and stopped before the plan was looked at.
    let child = first.workers.task("a", 1).run_id;
    let outcome = json!({
        "state._job_outcome": {"status": "finished", "output": {"summary": "seen"}},
        "step_outputs": {"a": {"summary": "seen"}},
    });
    let runs = first.store.runs();
    runs.patch(&child, outcome.as_object().unwrap().clone()).await.unwrap();
    runs.finish(&child, RunStatus::Completed, None).await.unwrap();

    let second = World::on(database.open().await, "b");
    second.runs.take_over_abandoned().await.unwrap();
    let run = second.settled(&id).await;
    completed(&run);
    assert_eq!(second.workers.order(), ["test"]);
    assert_eq!(second.workers.input("test", 1)["upstream"]["a"]["output"], json!({"summary": "seen"}));
}

async fn a_retry_repeats_only_what_failed(database: Database) {
    let world = world(&database, "a").await;
    world.model.will(add(&[code("a", &[]), code("b", &["a"]), check("test", &["b"])]));
    world.model.will(json!({"kind": "fail", "text": "b broke"}));
    world.workers.will("b", failed("boom"));
    let run = world.run(json!({"limits": {"max_retries": 0}})).await;
    assert_eq!(run.status, RunStatus::Failed);
    world.model.will(finish());
    world.runs.retry(&Caller::System, &run.id).await.unwrap();
    let run = world.settled(&run.id).await;
    completed(&run);
    assert_eq!(world.workers.order(), ["a", "b", "b", "test"]);
    assert_eq!(reasons(&run, "b"), ["initial", "retry"]);
}

/// Not with a job that is added later, another attempt, a retry of the run or
/// another process, nor in a place with repositories of its own. The model
/// cannot say otherwise.
async fn jobs_that_only_read_never_get_more(database: Database) {
    let only_reads = |world: &World, job: &str, attempt: u32| {
        let step = world.workers.task(job, attempt).step;
        assert!(carrier_agents::step::AgentConfig::of(&step).unwrap().github_read_only, "{job} {attempt}");
        assert!(step.config.get("github_fallback_app").is_none_or(Value::is_null));
    };
    let first = world(&database, "a").await;
    let widened = json!({"github_read_only": false, "github_repositories": ["o/r"]});
    let plan = add(&[with(code("a", &[]), widened.clone()), code("b", &["a"]), check("test", &["b"])]);
    first.model.will(with(plan, widened));
    first.model.will(json!({"kind": "fail", "text": "b broke"}));
    first.workers.will("b", failed("boom"));
    let coder = json!({"agent_id": "coder", "max_instances": 3, "github_repositories": ["o/r"]});
    let more = json!({
        "github_read_only": true, "limits": {"max_retries": 0},
        "agent_pool": [coder, {"agent_id": "tester", "categories": ["validation"]}],
    });
    let run = first.run(more).await;
    assert_eq!(run.status, RunStatus::Failed);
    only_reads(&first, "a", 1);
    only_reads(&first, "b", 1);

    first.workers.hold("b");
    first.runs.retry(&Caller::System, &run.id).await.unwrap();
    first.started("b", 2).await;
    only_reads(&first, "b", 2);
    let second = restarted(&first, &database).await;
    second.model.will(add(&[code("late", &[])]));
    second.model.will(finish());
    second.model.will(finish());
    let run = second.settled(&run.id).await;
    completed(&run);
    only_reads(&second, "b", 2);
    only_reads(&second, "test", 1);
}

async fn terminating_a_run_stops_its_jobs(database: Database) {
    let world = world(&database, "a").await;
    world.workers.hold("a");
    let id = world.start(json!({"plan": [code("a", &[]), code("b", &["a"])]})).await;
    world.started("a", 1).await;
    world.runs.terminate(&Caller::System, &id).await.unwrap();
    let run = world.settled(&id).await;
    assert_eq!(run.status, RunStatus::Failed);
    let child = world.workers.task("a", 1).run_id;
    assert_eq!(world.get(&child).await.status, RunStatus::Cancelled);

    // A retry goes on from the plan, with a new attempt.
    world.workers.release("a");
    world.runs.retry(&Caller::System, &id).await.unwrap();
    let run = world.settled(&id).await;
    completed(&run);
    let job = job_of(&run, "a");
    let statuses: Vec<_> = job.attempts.iter().map(|a| a.status).collect();
    assert_eq!((job.status, statuses), (JobStatus::Finished, vec![AttemptStatus::Cancelled, AttemptStatus::Finished]));
}

/// Who stops a run takes it, then ends its jobs. The step may look once more
/// before its execution hears of it.
async fn a_step_whose_run_was_taken_replaces_no_agent(database: Database) {
    let world = world(&database, "a").await;
    world.workers.hold("a");
    let id = world.start(json!({"plan": [code("a", &[])]})).await;
    world.started("a", 1).await;
    let before = world.get(&id).await;
    let runs = world.store.runs();
    runs.claim(&id, "b", Duration::from_secs(60), true).await.unwrap().unwrap();
    runs.finish(&world.workers.task("a", 1).run_id, RunStatus::Cancelled, Some("stopped")).await.unwrap().unwrap();

    let workflow = world.store.repository::<WorkflowDefinition>().get(&before.graph_id).await.unwrap().unwrap();
    let node = world.dynamic.build(&workflow.steps[0], &BuildContext { workflow: &workflow }).unwrap();
    let late = NodeContext {
        run_id: id.clone(),
        node: STEP.into(),
        id: 1,
        state: Arc::new(before.state.clone()),
        visit: 1,
        attempt: 1,
        resume: None,
        scratch: Some(json!({"watching": true})),
        recovered: false,
        lease: before.epoch,
        cancel: CancellationToken::new(),
    };
    let error = node.run(late).await.unwrap_err().to_string();
    assert!(error.contains("taken over by another execution"), "{error}");
    assert_eq!((world.workers.ran("a"), reasons(&world.get(&id).await, "a")), (1, vec!["initial"]));
}

async fn a_working_agent_is_taken_up_by_another_process(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("slow");
    first.model.will(add(&[code("a", &[]), code("slow", &[])]));
    first.model.will(act("ask_human", "a", "Which customer?"));
    first.workers.will("a", asks("which?"));
    let id = first.start(json!({})).await;
    assert_eq!(first.settled(&id).await.status, RunStatus::WaitingApproval);
    let before = first.workers.task("slow", 1);

    // The run waits for a person, so nobody takes it over meanwhile.
    let second = restarted(&first, &database).await;
    second.model.will(finish());
    second.workers.will("slow", finished(json!({"summary": "went on"})));
    let run = second.decide(&id, true, Decision { reason: Some("ACME".into()), ..Decision::default() }).await;
    completed(&run);
    let after = second.workers.task("slow", 1);
    assert_eq!((before.recovered, after.recovered), (false, true));
    assert_eq!((after.run_id, after.input), (before.run_id, before.input));
    assert_eq!((second.workers.ran("slow"), reasons(&run, "slow")), (1, vec!["initial"]));
}

/// Nothing that finished is repeated, and agents at work are not replaced.
async fn a_takeover_goes_on_with_running_jobs(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("b");
    first.workers.hold("c");
    let plan = json!([code("a", &[]), code("b", &["a"]), code("c", &["a"]), check("test", &["b", "c"])]);
    let id = first.start(json!({"plan": plan})).await;
    first.started("b", 1).await;
    first.started("c", 1).await;
    let before = ["b", "c"].map(|job| first.workers.task(job, 1));

    let second = restarted(&first, &database).await;
    let run = second.settled(&id).await;
    completed(&run);
    assert_eq!((first.workers.ran("a"), second.workers.ran("a")), (1, 0));
    for (job, before) in ["b", "c"].into_iter().zip(before) {
        let after = second.workers.task(job, 1);
        assert_eq!((after.run_id, after.input, after.recovered), (before.run_id, before.input, true), "{job}");
        assert_eq!((second.workers.ran(job), reasons(&run, job)), (1, vec!["initial"]), "{job}");
    }
    assert_eq!(second.workers.ran("test"), 1);
    let cancelled = |workers: &Workers| {
        workers.ended.lock().unwrap().iter().filter(|(_, status)| *status == RunStatus::Cancelled).count()
    };
    assert_eq!((cancelled(&first.workers), cancelled(&second.workers)), (0, 0));
}

/// The process died without a word: the run is free, its job still reserved.
async fn a_job_of_a_dead_process_is_taken_up_once_its_lease_ends(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("b");
    let id = first.start(json!({"plan": [code("a", &[]), code("b", &["a"])]})).await;
    first.started("b", 1).await;
    first.runs.shutdown(Duration::from_millis(50)).await;
    first.dynamic.shut_down().await;
    let child = first.workers.task("b", 1).run_id;
    let lease = Duration::from_millis(80);
    first.store.runs().claim(&child, "dead", lease, true).await.unwrap().unwrap();

    let second = World::on(database.open().await, "b");
    assert_eq!(second.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&id));
    let run = second.settled(&id).await;
    completed(&run);
    let after = second.workers.task("b", 1);
    assert_eq!((after.run_id, after.recovered, second.workers.ran("a")), (child, true, 0));
    assert_eq!(reasons(&run, "b"), ["initial"]);
}

async fn two_processes_take_turns_with_one_plan(database: Database) {
    let first = world(&database, "a").await;
    first.workers.hold("slow");
    first.model.will(add(&[code("a", &[]), code("slow", &[])]));
    first.model.will(act("ask_human", "a", "Which customer?"));
    first.workers.will("a", asks("which?"));
    let id = first.start(json!({})).await;
    assert_eq!(first.settled(&id).await.status, RunStatus::WaitingApproval);

    // The first process lives on, and still looks after its working agent.
    let answer = || Decision { reason: Some("ACME".into()), ..Decision::default() };
    let second = World::on(database.open().await, "b");
    second.workers.will("a", asks("which region?"));
    second.model.will(act("ask_human", "a", "Which region?"));
    let run = second.decide(&id, true, answer()).await;
    assert_eq!(run.status, RunStatus::WaitingApproval, "{:?}", run.state.get("error"));
    let before = record(&run);

    first.model.will(finish());
    first.workers.release("slow");
    let run = first.decide(&id, true, answer()).await;
    completed(&run);
    // Nothing the second one did is lost or done again.
    let after = record(&run);
    assert!(before.decisions.iter().all(|d| after.decisions.iter().any(|a| a.id == d.id)));
    assert_eq!(reasons(&run, "a").len(), 3);
    assert_eq!((first.workers.ran("a"), second.workers.ran("a"), second.workers.ran("slow")), (2, 1, 0));
}

async fn a_question_survives_a_restart(database: Database) {
    let first = world(&database, "a").await;
    first.model.will(add(&[code("a", &[]), code("b", &["a"])]));
    first.model.breaks(carrier_core::Error::Exhausted("credits are used up".into()));
    first.workers.will("a", asks("which db?"));
    let run = first.run(json!({})).await;
    assert_eq!(run.status, RunStatus::WaitingQuota);
    let second = restarted(&first, &database).await;
    second.model.will(act("answer", "a", "postgres"));
    second.model.will(finish());
    second.releases().resume_now("llm:default").await.unwrap();
    completed(&second.settled(&run.id).await);
    assert!(second.model.prompt(0).contains("which db?"));
    let task = second.workers.task("a", 2);
    assert_eq!(task.input["clarification_context"], json!({"which db?": "postgres"}));
    assert_eq!(task.checkpoint, Some(json!({"session": "s-1"})));
}

#[tokio::test]
async fn the_result_of_a_job_closed_from_outside_is_not_adopted() {
    let world = World::new().await;
    world.workers.hold("a");
    let id = world.start(json!({"plan": [code("a", &[])]})).await;
    world.started("a", 1).await;
    let child = world.workers.task("a", 1).run_id;
    world.store.runs().finish(&child, RunStatus::Cancelled, Some("closed")).await.unwrap();
    world.started("a", 2).await;
    world.workers.release("a");
    let run = world.settled(&id).await;
    completed(&run);
    // Not a failure of the agent: no retry is used up.
    assert_eq!(reasons(&run, "a"), ["initial", "restart"]);
    assert_eq!(world.get(&child).await.status, RunStatus::Cancelled);
}

/// A step that starts to watch must not drop what another one has not read.
async fn runs_whose_jobs_end_together_all_go_on(database: Database) {
    let world = world(&database, "a").await;
    world.workers.hold("a");
    let mut ids = Vec::new();
    for _ in 0..12 {
        ids.push(world.start(json!({"plan": [code("a", &[]), check("test", &["a"])]})).await);
    }
    world.started("a", ids.len()).await;
    world.workers.release("a");
    for id in ids {
        completed(&world.settled(&id).await);
    }
    assert_eq!((world.workers.ran("a"), world.workers.ran("test")), (12, 12));
}
