use carrier_core::interrupt::Decision;
use carrier_core::model::{Caller, Run, RunStatus};
use carrier_core::ports::RunStarter;
use carrier_core::{json, Value};

use crate::support::World;

async fn run(world: &World, steps: Value, on_finish: Value) -> Run {
    world.save(json!({"id": "wf", "steps": steps, "on_finish": on_finish})).await;
    let id = world.start_saved("wf").await;
    world.settled(&id).await
}

fn results(run: &Run) -> Vec<(&str, &str)> {
    let steps = run.state["_on_finish"]["steps"].as_object().unwrap();
    steps.iter().map(|(id, result)| (id.as_str(), result["status"].as_str().unwrap())).collect()
}

#[tokio::test]
async fn the_steps_see_how_the_run_ended() {
    let world = World::new();
    let finish = json!([{"id": "tell", "type": "notify"}]);
    let done = run(&world, json!([{"id": "a", "type": "work", "set": {"x": 1}}]), finish.clone()).await;
    assert_eq!((done.status, results(&done)), (RunStatus::Completed, vec![("tell", "finished")]));
    assert_eq!(done.state["_on_finish"]["status"], "completed");
    assert!(done.state["_on_finish"]["finished_at"].is_string());
    let seen = world.script.seen("tell");
    assert_eq!(
        (&seen["run_status"], &seen["run_error"], &seen["failed_step"]),
        (&json!("completed"), &json!(""), &json!(""))
    );
    assert_eq!((&seen["run_id"], &seen["workflow_id"], &seen["x"]), (&json!(done.id), &json!("wf"), &json!(1)));

    let failed = run(&world, json!([{"id": "a", "type": "work", "fail": "boom"}]), finish).await;
    assert_eq!((failed.status, results(&failed)), (RunStatus::Failed, vec![("tell", "finished")]));
    let seen = world.script.seen("tell");
    assert_eq!(
        (&seen["run_status"], &seen["run_error"], &seen["failed_step"]),
        (&json!("failed"), &json!("boom"), &json!("a"))
    );
}

#[tokio::test]
async fn the_steps_see_a_failure_that_did_not_stop_the_run() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "record_fail": "boom", "next": "in"},
        {"id": "in", "type": "join", "failure_policy": "or"},
    ]);
    let run = run(&world, steps, json!([{"id": "tell", "type": "notify"}])).await;
    assert_eq!(run.state["_on_finish"]["status"], "failed");
    let seen = world.script.seen("tell");
    assert_eq!(
        (&seen["run_status"], &seen["run_error"], &seen["failed_step"]),
        (&json!("failed"), &json!("step 'a' failed: boom"), &json!("a"))
    );
}

#[tokio::test]
async fn a_failing_step_neither_stops_the_next_nor_changes_the_status() {
    let world = World::new();
    let finish = json!([
        {"id": "bad", "type": "notify", "fail": "no channel"},
        {"id": "guarded", "type": "notify", "when": "run_error"},
        {"id": "good", "type": "notify", "when": "run_status == 'completed'"},
    ]);
    let run = run(&world, json!([{"id": "a", "type": "work"}]), finish).await;
    assert_eq!(run.status, RunStatus::Completed);
    let mut found = results(&run);
    found.sort_unstable();
    assert_eq!(found, [("bad", "failed"), ("good", "finished"), ("guarded", "skipped")]);
    assert_eq!(run.state["_on_finish"]["steps"]["bad"]["error"], "no channel");
}

#[tokio::test]
async fn it_waits_for_the_end_and_runs_once_even_over_a_retry() {
    let world = World::new();
    let steps =
        json!([{"id": "ok", "type": "human_approval"}, {"id": "b", "type": "work", "fail": "x", "fail_visits": 1}]);
    let paused = run(&world, steps, json!([{"id": "tell", "type": "notify"}])).await;
    assert_eq!((paused.status, world.script.count("tell")), (RunStatus::WaitingApproval, 0));
    world.runs.approve(&Caller::System, &paused.id, Decision::default()).await.unwrap();
    assert_eq!(world.settled(&paused.id).await.status, RunStatus::Failed);
    assert_eq!(world.script.count("tell"), 1);
    world.runs.retry(&Caller::System, &paused.id).await.unwrap();
    assert_eq!(world.settled(&paused.id).await.status, RunStatus::Completed);
    assert_eq!(world.script.count("tell"), 1);
}

#[tokio::test]
async fn nothing_is_recorded_without_steps() {
    let world = World::new();
    let run = run(&world, json!([{"id": "a", "type": "work"}]), json!([])).await;
    assert!(!run.state.contains_key("_on_finish"));
}

#[tokio::test]
async fn comments_are_left_out_once_the_pull_request_is_closed() {
    let world = World::new();
    let finish = json!([
        {"id": "comment", "type": "github", "operation": "comment"},
        {"id": "status", "type": "github", "operation": "set_status"},
    ]);
    let run = run(&world, json!([{"id": "a", "type": "work", "cancel_run": "PR closed"}]), finish).await;
    assert_eq!(run.status, RunStatus::Cancelled);
    let mut found = results(&run);
    found.sort_unstable();
    assert_eq!(found, [("comment", "skipped"), ("status", "finished")]);
}

/// Nobody has to answer any more, so the run is cancelled, and says so.
#[tokio::test]
async fn a_withdrawn_request_cancels_the_run() {
    let world = World::new();
    let steps = json!([{"id": "ok", "type": "human_approval"}, {"id": "after", "type": "work"}]);
    let paused = run(&world, steps, json!([{"id": "tell", "type": "notify"}])).await;
    assert_eq!(paused.status, RunStatus::WaitingApproval);
    assert!(world.runs.card(&paused.id).await.unwrap().is_some());
    assert!(world.runs.withdraw(&paused.id, "the pull request was closed").await.unwrap());
    let ended = world.get(&paused.id).await;
    assert_eq!((ended.status, world.script.count("after")), (RunStatus::Cancelled, 0));
    assert_eq!(
        (&ended.state["error"], &ended.state["_pr_closed_cancel"]),
        (&json!("the pull request was closed"), &json!(true))
    );
    assert_eq!(results(&ended), [("tell", "finished")]);
    // Too late to answer, and nothing to withdraw twice.
    assert!(world.runs.approve(&Caller::System, &paused.id, Decision::default()).await.is_err());
    assert!(world.runs.card(&paused.id).await.unwrap().is_none());
    assert!(!world.runs.withdraw(&paused.id, "again").await.unwrap());
}
