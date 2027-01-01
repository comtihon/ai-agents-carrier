//! A process may die between any two writes. Each test starts from what such a
//! death leaves in storage.

use std::time::Duration;

use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, Run, RunStatus, StepStatus};
use carrier_core::ports::{KeyValueStore, RunStarter, RunStore, StartRun};
use carrier_core::{json, Error, Value};
use carrier_graph::{Checkpoint, Checkpointer, TokenStatus};

use crate::support::{eventually, World};

const SYSTEM: Caller = Caller::System;

fn approval() -> Value {
    json!([{"id": "ok", "type": "human_approval"}, {"id": "after", "type": "work"}])
}

fn yes() -> Value {
    Resume::Decision(Decision { approved: true, ..Decision::default() }).into_value()
}

/// Leave a value for a step as a process does that does not execute the run.
async fn leave_mail(world: &World, run: &Run, step: &str) {
    let namespace = format!("run_mail:{}", run.id);
    world.store.key_values().set(&namespace, step, yes(), None).await.unwrap();
}

/// The run belongs to a process that is gone.
async fn abandon(world: &World, run: &Run) {
    world.store.runs().claim(&run.id, "gone", Duration::ZERO, true).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
}

async fn checkpoint(world: &World, id: &str) -> Checkpoint {
    world.store.checkpointer().load(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn an_answer_that_came_while_the_run_paused_is_taken_by_a_peer() {
    let world = World::new();
    let run = world.run(approval()).await;
    leave_mail(&world, &run, "ok").await;
    abandon(&world, &run).await;
    assert_eq!(world.runs.take_over_abandoned().await.unwrap(), std::slice::from_ref(&run.id));
    assert_eq!(world.settled(&run.id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn a_paused_run_nobody_answered_is_only_released() {
    let world = World::new();
    let run = world.run(approval()).await;
    abandon(&world, &run).await;
    world.runs.take_over_abandoned().await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, run.owner_id), (RunStatus::WaitingApproval, None));
    assert!(world.runs.take_over_abandoned().await.unwrap().is_empty());
}

/// The first answer counts, even if whoever took it died before waking the run.
#[tokio::test]
async fn a_second_answer_wakes_the_run_for_the_first() {
    let world = World::new();
    let run = world.run(approval()).await;
    leave_mail(&world, &run, "ok").await;
    let again = world.runs.reject(&SYSTEM, &run.id, Decision::default()).await;
    assert_eq!(again, Err(Error::Conflict("Step 'ok' was already answered".into())));
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["ok"]), (RunStatus::Completed, &json!(true)));
}

#[tokio::test]
async fn an_answer_is_not_used_for_the_next_question_too() {
    let steps = json!([
        {"id": "ok", "type": "human_approval"},
        {"id": "count", "type": "work", "count": "n"},
        {"id": "more", "type": "switch", "routes": [{"when": "n < 2", "next": "ok"}, {"next": "END"}]},
    ]);
    let world = World::new();
    let run = world.run(steps).await;
    // The answer is committed, but still in the mailbox.
    let mut taken = checkpoint(&world, &run.id).await;
    taken.tokens[0].status = TokenStatus::Ready;
    taken.tokens[0].resume = Some(yes());
    taken.seq += 1;
    world.store.checkpointer().commit(&taken).await.unwrap();
    leave_mail(&world, &run, "ok").await;
    world.store.runs().transition(&run.id, &[RunStatus::WaitingApproval], RunStatus::Running).await.unwrap();
    abandon(&world, &run).await;
    world.runs.take_over_abandoned().await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["n"]), (RunStatus::WaitingApproval, &json!(1)));
}

/// Checked before the execution has had a chance to do anything.
#[tokio::test]
async fn a_retry_and_a_restart_are_stored_when_they_are_confirmed() {
    let steps = json!([
        {"id": "a", "type": "work", "set": {"x": 1}},
        {"id": "b", "type": "work", "fail": "boom", "fail_visits": 1},
    ]);
    let world = World::new();
    let failed = world.run(steps).await;
    assert_eq!((failed.status, failed.current_step.as_deref()), (RunStatus::Failed, Some("b")));
    let retried = world.runs.retry(&SYSTEM, &failed.id).await.unwrap();
    assert_eq!((retried.status, retried.step_statuses["b"]), (RunStatus::Running, StepStatus::Pending));
    let token = checkpoint(&world, &failed.id).await.tokens.remove(0);
    assert_eq!((token.node.as_str(), token.status), ("b", TokenStatus::Ready));

    assert_eq!(world.settled(&failed.id).await.status, RunStatus::Completed);
    let again = world.runs.restart_from(&SYSTEM, &failed.id, "a").await.unwrap();
    assert!(again.step_outputs.is_empty() && !again.state.contains_key("x"), "{again:?}");
    let token = checkpoint(&world, &failed.id).await.tokens.remove(0);
    assert_eq!((token.node.as_str(), token.status), ("a", TokenStatus::Ready));
    assert_eq!(world.settled(&failed.id).await.state["x"], 1);
}

#[tokio::test]
async fn a_retry_keeps_how_the_steps_before_it_ended() {
    let steps = json!([
        {"id": "soft", "type": "work", "soft_fail": "never mind"},
        {"id": "slow", "type": "work", "block": true},
    ]);
    let world = World::new();
    let id = world.start(steps).await;
    for _ in 0..2 {
        let started = world.script.count("slow") + 1;
        eventually("the step runs", || async { world.script.count("slow") == started }).await;
        let run = world.runs.terminate(&SYSTEM, &id).await.unwrap();
        assert_eq!((run.current_step.as_deref(), run.step_statuses["slow"]), (Some("slow"), StepStatus::Failed));
        world.runs.idle().await;
        let run = world.runs.retry(&SYSTEM, &id).await.unwrap();
        assert_eq!((run.step_statuses["soft"], run.step_statuses["slow"]), (StepStatus::Failed, StepStatus::Pending));
    }
    world.script.gate.add_permits(3);
    let run = world.settled(&id).await;
    assert_eq!((run.status, run.step_statuses["slow"]), (RunStatus::Completed, StepStatus::Finished));
}

#[tokio::test]
async fn a_failure_a_fan_in_let_pass_is_known_after_a_crash() {
    let steps = json!([
        {"id": "bad", "type": "work", "record_fail": "boom", "next": "in"},
        {"id": "in", "type": "join", "failure_policy": "or", "next": "tail"},
        {"id": "tail", "type": "work"},
    ]);
    let world = World::new();
    let ended = world.run(steps).await;
    assert_eq!(ended.status, RunStatus::Failed);
    // The process died after the last commit, and after one whose events never
    // reached the document.
    for unseen in [false, true] {
        world.store.runs().transition(&ended.id, &[RunStatus::Failed], RunStatus::Running).await.unwrap();
        world.store.runs().unset_state(&ended.id, &["error".to_owned()]).await.unwrap();
        if unseen {
            let read = world.get(&ended.id).await;
            let mut lost = read.clone();
            lost.step_statuses.insert("bad".into(), StepStatus::Running);
            lost.step_outputs.shift_remove("bad");
            world.store.runs().update_changed(&read, &lost).await.unwrap();
        }
        abandon(&world, &ended).await;
        world.runs.take_over_abandoned().await.unwrap();
        let run = world.settled(&ended.id).await;
        assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &ended.state["error"]), "{unseen}");
        assert_eq!(run.step_statuses, ended.step_statuses);
        assert_eq!(run.step_outputs["bad"], ended.step_outputs["bad"]);
    }
    assert_eq!(world.script.count("tail"), 1);
}

/// A step that starts a run may die before it learns that the run exists.
#[tokio::test]
async fn a_run_with_a_given_id_is_started_once() {
    let world = World::new();
    world.save(json!({"id": "wf", "steps": [{"id": "a", "type": "work"}]})).await;
    let request = StartRun {
        run_id: Some("chosen".into()),
        workflow_id: "wf".into(),
        user_request: "go".into(),
        ..StartRun::default()
    };
    for _ in 0..2 {
        assert_eq!(world.runs.start(request.clone()).await.unwrap(), "chosen");
        world.runs.idle().await;
    }
    assert_eq!(world.script.count("a"), 1);
}
