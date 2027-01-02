use std::collections::BTreeMap;

use carrier_core::interrupt::{Decision, Resume};
use carrier_core::model::{Caller, Permission, Run, RunKind, RunStatus, RunnerWorkspace, StepStatus};
use carrier_core::ports::{KeyValueStore, RunResumer, RunStarter, RunStore, StartRun};
use carrier_core::{json, Error, Object, Value};
use chrono::Utc;

use crate::support::{eventually, user, World};

const SYSTEM: Caller = Caller::System;

fn decision() -> Decision {
    Decision::default()
}

fn object(value: Value) -> Object {
    value.as_object().unwrap().clone()
}

fn agent_output(output: Value) -> Resume {
    Resume::AgentOutput { output: object(output) }
}

fn gated() -> Value {
    json!([
        {"id": "plan", "type": "work", "set": {"planned": true}},
        {"id": "approve", "type": "human_approval", "output_key": "approved",
         "routes": [{"when": "approved", "next": "implement"}, {"next": "report"}]},
        {"id": "implement", "type": "work", "next": "END"},
        {"id": "report", "type": "work", "next": "END"},
    ])
}

fn conflict(text: &str) -> Error {
    Error::Conflict(text.into())
}

#[tokio::test]
async fn an_approval_pauses_and_the_decision_routes() {
    let world = World::new();
    let run = world.run(gated()).await;
    assert_eq!((run.status, run.current_step.as_deref()), (RunStatus::WaitingApproval, Some("approve")));
    assert_eq!(run.step_statuses["approve"], StepStatus::WaitingApproval);
    assert_eq!(run.step_outputs["__interrupt__"][0]["value"], json!({"plan": "the plan"}));
    assert_eq!(run.owner_id, None);

    let corrected = Decision { corrections: object(json!({"plan": "better"})), ..decision() };
    let running = world.runs.approve(&SYSTEM, &run.id, corrected).await.unwrap();
    assert!(!matches!(running.status, RunStatus::WaitingApproval));
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["plan"]), (RunStatus::Completed, &json!("better")));
    assert_eq!((world.script.count("plan"), world.script.count("implement"), world.script.count("report")), (1, 1, 0));
    assert!(!run.step_outputs.contains_key("__interrupt__"));
}

#[tokio::test]
async fn a_rejected_run_ends_as_rejected_unless_the_step_goes_on_with_it() {
    let world = World::new();
    let run = world.run(gated()).await;
    let reason = Decision { reason: Some("no".into()), ..decision() };
    world.runs.reject(&SYSTEM, &run.id, reason).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["reject_reason"]), (RunStatus::Rejected, &json!("no")));
    assert_eq!((world.script.count("implement"), world.script.count("report")), (0, 1));

    let run = world.run(json!([{"id": "dyn", "type": "human_approval", "replans": true}])).await;
    world.runs.reject(&SYSTEM, &run.id, decision()).await.unwrap();
    assert_eq!(world.settled(&run.id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn a_rejection_is_forgotten_when_the_run_pauses_again() {
    let world = World::new();
    let run =
        world.run(json!([{"id": "one", "type": "human_approval"}, {"id": "two", "type": "human_approval"}])).await;
    world.runs.reject(&SYSTEM, &run.id, decision()).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, run.current_step.as_deref()), (RunStatus::WaitingApproval, Some("two")));
    world.runs.approve(&SYSTEM, &run.id, decision()).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!((&run.state["one"], &run.state["two"]), (&json!(false), &json!(true)));
}

#[tokio::test]
async fn of_two_decisions_one_counts() {
    let world = World::new();
    let run = world.run(gated()).await;
    let (a, b) = tokio::join!(
        world.runs.approve(&SYSTEM, &run.id, decision()),
        world.runs.approve(&SYSTEM, &run.id, decision())
    );
    assert_eq!([&a, &b].iter().filter(|r| r.is_ok()).count(), 1, "{a:?} {b:?}");
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, world.script.count("implement")), (RunStatus::Completed, 1));
    let late = world.runs.approve(&SYSTEM, &run.id, decision()).await;
    assert_eq!(late, Err(conflict("Run is not awaiting approval (status: completed)")));
}

#[tokio::test]
async fn questions_are_answered_through_the_approval() {
    let world = World::new();
    let run = world.run(json!([{"id": "ask", "type": "ask_context", "output_key": "answers"}])).await;
    assert_eq!((run.status, run.step_statuses["ask"]), (RunStatus::WaitingApproval, StepStatus::WaitingClarification));
    assert_eq!(
        run.step_outputs["__interrupt__"][0]["value"],
        json!({"type": "ask_context", "questions": ["Which repo?"]})
    );
    let answers = Decision { corrections: object(json!({"0": "carrier"})), ..decision() };
    world.runs.approve(&SYSTEM, &run.id, answers).await.unwrap();
    assert_eq!(world.settled(&run.id).await.state["answers"], json!({"0": "carrier"}));
}

#[tokio::test]
async fn one_branch_can_be_approved_while_another_runs() {
    let world = World::new();
    let id = world
        .start(json!([
            {"id": "fan", "type": "parallel", "targets": ["ok", "slow"]},
            {"id": "ok", "type": "human_approval", "next": "in"},
            {"id": "slow", "type": "work", "block": true, "next": "in"},
            {"id": "in", "type": "join"},
        ]))
        .await;
    let is_waiting = || async { world.get(&id).await.step_statuses["ok"] == StepStatus::WaitingApproval };
    eventually("the approval shows", is_waiting).await;
    assert_eq!(world.get(&id).await.status, RunStatus::Running);
    world.runs.approve(&SYSTEM, &id, decision()).await.unwrap();
    world.script.gate.add_permits(1);
    assert_eq!(world.settled(&id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn an_agents_output_continues_the_run_and_its_error_fails_it() {
    let steps = json!([{"id": "code", "type": "agent", "output_key": "result"}, {"id": "after", "type": "work"}]);
    let world = World::new();
    let run = world.run(steps.clone()).await;
    assert_eq!((run.status, run.agent_url.as_deref()), (RunStatus::WaitingAgent, Some("http://code")));
    world.runs.resume(&run.id, None, agent_output(json!({"text": "done"}))).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["result"]), (RunStatus::Completed, &json!({"text": "done"})));
    let late = world.runs.resume(&run.id, None, agent_output(json!({}))).await;
    assert_eq!(late, Err(conflict("Run is not in a state to receive agent output (status=completed)")));

    let run = world.run(steps).await;
    world.runs.resume(&run.id, None, Resume::AgentFailed { error: "Agent error: out of memory".into() }).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("Agent error: out of memory")));
    assert_eq!(run.step_outputs["code"], json!({"error": "Agent error: out of memory"}));

    // Retrying launches the agent again.
    world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, run.state.get("error")), (RunStatus::WaitingAgent, None));
}

#[tokio::test]
async fn a_value_arriving_at_another_replica_reaches_the_executing_one() {
    let world = World::new();
    let id = world
        .start(json!([
            {"id": "fan", "type": "parallel", "targets": ["code", "slow"]},
            {"id": "code", "type": "agent", "next": "in"},
            {"id": "slow", "type": "work", "block": true, "next": "in"},
            {"id": "in", "type": "join"},
        ]))
        .await;
    eventually("the agent runs", || async { world.get(&id).await.agent_url.is_some() }).await;
    let peer = world.peer("b");
    peer.runs.resume(&id, Some("code"), Resume::AgentOutput { output: Object::new() }).await.unwrap();
    eventually("the output arrived", || async { world.get(&id).await.step_statuses["code"] == StepStatus::Finished })
        .await;
    let mail = world.store.key_values().keys(&format!("run_mail:{id}")).await.unwrap();
    assert!(mail.is_empty(), "{mail:?}");
    world.script.gate.add_permits(1);
    assert_eq!(world.settled(&id).await.status, RunStatus::Completed);
    assert_eq!(peer.script.visits().len(), 0);
}

#[tokio::test]
async fn retry_repeats_only_the_failed_step() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "a", "type": "work", "set": {"x": 1}},
            {"id": "b", "type": "work", "fail": "flaky", "fail_visits": 1},
            {"id": "c", "type": "work"},
        ]))
        .await;
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("flaky")));
    assert_eq!(run.step_outputs["b"], json!({"error": "flaky"}));
    assert_eq!(run.step_statuses["c"], StepStatus::Pending);
    let running = world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    assert_eq!((running.status, running.step_statuses["b"]), (RunStatus::Running, StepStatus::Pending));
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, run.state.get("error")), (RunStatus::Completed, None));
    assert_eq!([world.script.count("a"), world.script.count("b"), world.script.count("c")], [1, 2, 1]);
}

/// What comes after the fan-in has run already, without the failed branch.
#[tokio::test]
async fn retry_of_a_run_that_came_to_its_end_repeats_only_what_failed() {
    let join = json!({"id": "in", "type": "join", "failure_policy": "or", "next": "tail"});
    let first = json!({"id": "in", "type": "proceed_or", "next": "tail"});
    for fan_in in [join, first] {
        let world = World::new();
        let run = world
            .run(json!([
                {"id": "fan", "type": "parallel", "targets": ["good", "slow"]},
                {"id": "good", "type": "work", "next": "in"},
                {"id": "slow", "type": "work", "next": "bad"},
                {"id": "bad", "type": "work", "record_fail": "boom", "fail_visits": 2, "next": "in"},
                fan_in,
                {"id": "tail", "type": "work"},
            ]))
            .await;
        let running = world.runs.retry(&SYSTEM, &run.id).await.unwrap();
        assert_eq!((running.status, running.step_statuses["bad"]), (RunStatus::Running, StepStatus::Pending));
        assert_eq!((running.step_statuses["tail"], running.state.get("error")), (StepStatus::Finished, None));
        let run = world.settled(&run.id).await;
        assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("step 'bad' failed: boom")));

        world.runs.retry(&SYSTEM, &run.id).await.unwrap();
        let run = world.settled(&run.id).await;
        assert_eq!((json!(run.outcome()), run.state.get("error")), (json!("succeeded"), None));
        assert_eq!(["good", "slow", "bad", "tail"].map(|step| world.script.count(step)), [1, 1, 3, 1]);
    }
}

/// A branch that was stopped goes on first; the failure it left behind is the
/// next retry's.
#[tokio::test]
async fn retry_goes_on_where_the_run_stopped_before_it_repeats_what_a_fan_in_let_pass() {
    let world = World::new();
    let run = world
        .run(json!([
            {"id": "fan", "type": "parallel", "targets": ["good", "bad"]},
            {"id": "good", "type": "work", "next": "in"},
            {"id": "bad", "type": "work", "record_fail": "boom", "fail_visits": 1, "next": "in"},
            {"id": "in", "type": "join", "failure_policy": "or", "next": "tail"},
            {"id": "tail", "type": "work", "fail": "late", "fail_visits": 1},
        ]))
        .await;
    assert_eq!(run.state["error"], "late");
    world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("step 'bad' failed: boom")));
    world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    assert_eq!(json!(world.settled(&run.id).await.outcome()), "succeeded");
    assert_eq!(["good", "bad", "tail"].map(|step| world.script.count(step)), [1, 2, 2]);
}

#[tokio::test]
async fn a_run_restarted_behind_a_failed_step_still_has_it() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "fail": "boom", "fail_visits": 2},
        {"id": "b", "type": "work"},
        {"id": "c", "type": "work"},
    ]);
    let run = world.run(steps).await;
    world.runs.restart_from(&SYSTEM, &run.id, "b").await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("step 'a' failed: boom")));
    assert_eq!(world.script.count("b"), 1);
    // What came after the restart is done, however often the step is retried.
    world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    assert_eq!(world.settled(&run.id).await.status, RunStatus::Failed);
    world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    assert_eq!(json!(world.settled(&run.id).await.outcome()), "succeeded");
    assert_eq!(["a", "b", "c"].map(|step| world.script.count(step)), [3, 1, 1]);
}

/// The step between the failed one and the restart never ran.
#[tokio::test]
async fn a_retry_runs_what_a_restart_left_out() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "fail": "boom", "fail_visits": 1},
        {"id": "b", "type": "work"},
        {"id": "c", "type": "work"},
    ]);
    let run = world.run(steps).await;
    world.runs.restart_from(&SYSTEM, &run.id, "c").await.unwrap();
    assert_eq!(world.settled(&run.id).await.status, RunStatus::Failed);
    world.runs.retry(&SYSTEM, &run.id).await.unwrap();
    assert_eq!(json!(world.settled(&run.id).await.outcome()), "succeeded");
    assert_eq!(["a", "b", "c"].map(|step| world.script.count(step)), [2, 1, 1]);
}

/// The restart is behind the fan-in; the failure is still from before it.
#[tokio::test]
async fn after_a_restart_a_retry_still_ends_at_the_fan_in_that_went_on() {
    let join = json!({"id": "in", "type": "join", "failure_policy": "or", "next": "tail"});
    let first = json!({"id": "in", "type": "proceed_or", "next": "tail"});
    for fan_in in [join, first] {
        let world = World::new();
        let steps = json!([
            {"id": "fan", "type": "parallel", "targets": ["good", "bad"]},
            {"id": "good", "type": "work", "next": "in"},
            {"id": "bad", "type": "work", "record_fail": "boom", "fail_visits": 1, "next": "in"},
            fan_in,
            {"id": "tail", "type": "work"},
        ]);
        let run = world.run(steps).await;
        world.runs.restart_from(&SYSTEM, &run.id, "tail").await.unwrap();
        let run = world.settled(&run.id).await;
        assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("step 'bad' failed: boom")));
        world.runs.retry(&SYSTEM, &run.id).await.unwrap();
        assert_eq!(json!(world.settled(&run.id).await.outcome()), "succeeded");
        assert_eq!(["good", "bad", "tail"].map(|step| world.script.count(step)), [1, 2, 2]);
    }
}

#[tokio::test]
async fn restart_discards_the_step_and_what_follows() {
    let world = World::new();
    let steps = json!([
        {"id": "a", "type": "work", "set": {"x": 1}},
        {"id": "b", "type": "work", "set": {"y": 1}},
        {"id": "c", "type": "work", "set": {"z": 1}},
    ]);
    let run = world.run(steps).await;
    let running = world.runs.restart_from(&SYSTEM, &run.id, "b").await.unwrap();
    assert_eq!(running.step_statuses["a"], StepStatus::Finished);
    assert_eq!(running.step_statuses["c"], StepStatus::Pending);
    assert!(!running.step_outputs.contains_key("b") && running.step_outputs.contains_key("a"));
    let run = world.settled(&run.id).await;
    assert_eq!(run.status, RunStatus::Completed);
    assert_eq!([world.script.count("a"), world.script.count("b"), world.script.count("c")], [1, 2, 2]);
    let seen = world.script.seen("b");
    assert_eq!((seen.get("x"), seen.get("y"), seen.get("z")), (Some(&json!(1)), None, None));

    let unknown = world.runs.restart_from(&SYSTEM, &run.id, "nope").await;
    assert_eq!(unknown, Err(conflict("Unknown step_id: nope")));
}

#[tokio::test]
async fn terminate_stops_the_steps_and_the_run_can_be_retried() {
    let world = World::new();
    let id = world.start(json!([{"id": "slow", "type": "work", "block": true}, {"id": "b", "type": "work"}])).await;
    eventually("the step runs", || async { world.script.count("slow") == 1 }).await;
    let restart = world.runs.restart_from(&SYSTEM, &id, "slow").await;
    assert_eq!(restart, Err(conflict("Cannot restart a currently running workflow")));

    // From a replica that does not execute it.
    let run = world.peer("b").runs.terminate(&SYSTEM, &id).await.unwrap();
    assert_eq!((run.status, &run.state["error"]), (RunStatus::Failed, &json!("Terminated by user")));
    let run = world.settled(&id).await;
    assert_eq!((run.status, run.step_statuses["slow"]), (RunStatus::Failed, StepStatus::Failed));
    let again = world.runs.terminate(&SYSTEM, &id).await;
    assert_eq!(again, Err(conflict("Run is not active (status: failed)")));

    world.script.gate.add_permits(1);
    world.runs.retry(&SYSTEM, &id).await.unwrap();
    assert_eq!(world.settled(&id).await.status, RunStatus::Completed);
    assert_eq!(*world.listener.ended.lock().unwrap(), [(id, RunStatus::Completed)]);
}

#[tokio::test]
async fn refusals_have_the_known_codes_and_texts() {
    let world = World::new();
    let run = world.run(gated()).await;
    let reader = user("ada", &[Permission::Access, Permission::Read]);
    let forbidden = Error::Forbidden(
        "Missing 'write' permission: controlling a run requires a role that grants write access.".into(),
    );
    assert_eq!(world.runs.approve(&reader, &run.id, decision()).await, Err(forbidden.clone()));
    assert_eq!(world.runs.terminate(&reader, &run.id).await, Err(forbidden.clone()));
    assert_eq!(world.runs.retry(&reader, &run.id).await, Err(forbidden));
    assert_eq!(world.runs.retry(&SYSTEM, "nope").await, Err(Error::NotFound("Run not found".into())));
    let retry = world.runs.retry(&SYSTEM, &run.id).await;
    assert_eq!(retry, Err(conflict("Run is not in failed state (status=waiting_approval)")));
    let terminate = world.runs.terminate(&SYSTEM, &run.id).await;
    assert_eq!(terminate, Err(conflict("Run is not active (status: waiting_approval)")));
    world.runs.reject(&SYSTEM, &run.id, decision()).await.unwrap();
    world.settled(&run.id).await;
    let restart = world.runs.restart_from(&SYSTEM, &run.id, "plan").await;
    assert_eq!(restart, Err(conflict("Cannot restart a rejected run")));

    let start = |id: &str| StartRun { workflow_id: id.into(), ..StartRun::default() };
    assert_eq!(world.runs.start(start("nope")).await, Err(Error::NotFound("Workflow 'nope' not found".into())));
}

#[tokio::test]
async fn runs_of_a_workflow_one_cannot_see_do_not_exist() {
    let world = World::new();
    world.save(json!({"id": "private", "owner_id": "eve", "visibility": "private", "steps": gated()})).await;
    let id = world.start_saved("private").await;
    world.settled(&id).await;
    let (ada, eve) = (user("ada", &[Permission::Write]), user("eve", &[Permission::Write]));
    let unknown = Error::NotFound("Run not found".into());
    assert_eq!(world.runs.get(&ada, &id).await, Err(unknown.clone()));
    assert_eq!(world.runs.approve(&ada, &id, decision()).await, Err(unknown));
    assert_eq!(world.get(&id).await.status, RunStatus::WaitingApproval);
    let start = StartRun { workflow_id: "private".into(), ..StartRun::default() };
    let refused = world.runs.start_as(&ada, start).await;
    assert_eq!(refused, Err(Error::NotFound("Workflow 'private' not found".into())));
    world.runs.approve(&eve, &id, decision()).await.unwrap();
}

#[tokio::test]
async fn a_run_keeps_who_started_it() {
    let world = World::new();
    world.save(json!({"id": "wf", "steps": gated()})).await;
    let start = || StartRun { workflow_id: "wf".into(), started_by: Some("somebody".into()), ..StartRun::default() };
    let by_ada = world.runs.start_as(&user("ada", &[Permission::Write]), start()).await.unwrap();
    assert_eq!(world.get(&by_ada.id).await.started_by.as_deref(), Some("ada"));
    let by_carrier = world.runs.start_as(&Caller::System, start()).await.unwrap();
    assert_eq!(world.get(&by_carrier.id).await.started_by, None);
}

#[tokio::test]
async fn a_disabled_workflow_starts_nothing_but_paused_runs_can_be_closed() {
    let world = World::new();
    let steps = json!([{"id": "ok", "type": "human_approval"}, {"id": "x", "type": "work", "fail": "boom"}]);
    world.save(json!({"id": "wf", "name": "Flow", "steps": steps})).await;
    let id = world.start_saved("wf").await;
    world.settled(&id).await;
    world.save(json!({"id": "wf", "name": "Flow", "enabled": false, "steps": steps})).await;
    let disabled = conflict("Workflow 'wf (Flow)' is disabled and cannot be started. Enable it before starting a run.");
    let start = StartRun { workflow_id: "wf".into(), ..StartRun::default() };
    assert_eq!(world.runs.start(start).await, Err(disabled.clone()));
    assert_eq!(world.runs.check("wf").await, Err(disabled.clone()));
    world.runs.approve(&SYSTEM, &id, decision()).await.unwrap();
    assert_eq!(world.settled(&id).await.status, RunStatus::Failed);
    assert_eq!(world.runs.retry(&SYSTEM, &id).await, Err(disabled.clone()));
    assert_eq!(world.runs.restart_from(&SYSTEM, &id, "x").await, Err(disabled));
}

#[tokio::test]
async fn deleting_a_run_removes_what_it_stored() {
    let world = World::new();
    let run = world.run(json!([{"id": "a", "type": "work", "set": {"big": "x".repeat(1000)}}])).await;
    let refused = world.runs.delete(&user("ada", &[Permission::Write]), &run.id).await;
    assert_eq!(refused, Err(Error::Forbidden("Missing 'delete' permission".into())));
    world.runs.delete(&SYSTEM, &run.id).await.unwrap();
    assert_eq!(world.store.runs().get(&run.id).await.unwrap(), None);
    let prefix = format!("runs/{}/", run.id);
    assert!(carrier_core::ports::BlobStore::list(&world.blobs, &prefix).await.unwrap().is_empty());
    assert_eq!(world.runs.delete(&SYSTEM, &run.id).await, Err(Error::NotFound("Run not found".into())));
}

#[tokio::test]
async fn only_the_newest_runs_are_kept_when_asked() {
    let world = World::new();
    world.save(json!({"id": "tick", "keep_runs": 2, "steps": [{"id": "a", "type": "work"}]})).await;
    let mut ids = Vec::new();
    for _ in 0..4 {
        let id = world.start_saved("tick").await;
        world.settled(&id).await;
        if ids.is_empty() {
            let mut job = Run::new("job", "tick", "go");
            (job.kind, job.status) = (RunKind::Job, RunStatus::Completed);
            job.parent_run_id = Some(id.clone());
            world.store.runs().create(&job).await.unwrap();
            let place = RunnerWorkspace {
                runner_id: "m".into(),
                dir: "/work/job".into(),
                step_id: "s".into(),
                recorded_at: Utc::now(),
            };
            world.store.runs().add_workspace("job", &place).await.unwrap();
        }
        ids.push(id);
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    let mut kept = Vec::new();
    for id in &ids {
        kept.push(world.store.runs().get(id).await.unwrap().is_some());
    }
    assert_eq!(kept, [false, false, true, true]);
    // Listeners hear of every one, jobs included, with what it held.
    eventually("all are cleaned up after", || async { world.listener.deleted.lock().unwrap().len() == 3 }).await;
    let told: BTreeMap<String, usize> = world.listener.deleted.lock().unwrap().iter().cloned().collect();
    let expected = [(ids[0].clone(), 0), (ids[1].clone(), 0), ("job".to_owned(), 1)];
    assert_eq!(told, BTreeMap::from(expected));
}

#[tokio::test]
async fn state_written_past_the_checkpoint_survives_the_next_commit() {
    let world = World::new();
    let id = world.start(json!([{"id": "slow", "type": "work", "block": true}, {"id": "b", "type": "work"}])).await;
    eventually("the step runs", || async { world.script.count("slow") == 1 }).await;
    let progress =
        json!({"state._agent_progress_slow": {"turn": 3}, "state.stray": 1, "state._pending_question": null});
    world.store.runs().patch(&id, object(progress)).await.unwrap();
    world.script.gate.add_permits(1);
    let run: Run = world.settled(&id).await;
    assert_eq!(run.state["_agent_progress_slow"], json!({"turn": 3}));
    assert!(!run.state.contains_key("stray"));
    // Live keys belong to whoever writes them, and null is how one is taken back.
    assert!(run.state.get("_pending_question").is_none_or(Value::is_null));
}

/// A person's reply, and what else a working agent keeps on the document, must
/// not be erased by the commits of a parallel step.
#[tokio::test]
async fn live_keys_of_one_step_survive_the_commits_of_another() {
    let world = World::new();
    let id = world
        .start(json!([
            {"id": "fan", "type": "parallel", "targets": ["code", "x"]},
            {"id": "code", "type": "agent", "next": "in"},
            {"id": "x", "type": "work", "block": true},
            {"id": "y", "type": "work", "block": true, "next": "in"},
            {"id": "in", "type": "join"},
        ]))
        .await;
    eventually("x runs", || async { world.script.count("x") == 1 }).await;
    let written: Vec<(String, Value)> = carrier_core::live::ALL
        .iter()
        .map(|key| (if key.ends_with('_') { format!("{key}code") } else { (*key).to_owned() }, json!([])))
        .chain([("_pending_answer".to_owned(), json!("yes"))])
        .collect();
    let fields = written.iter().map(|(key, value)| (format!("state.{key}"), value.clone())).collect();
    world.store.runs().patch(&id, fields).await.unwrap();
    // `x` ends and `y` starts: commits that know nothing of these keys.
    world.script.gate.add_permits(1);
    eventually("y runs", || async { world.script.count("y") == 1 }).await;
    let state = world.get(&id).await.state;
    assert_eq!(state["_pending_answer"], "yes");
    for (key, _) in &written {
        assert!(state.contains_key(key), "{key} was erased");
    }
    world.script.gate.add_permits(1);
    world.settled(&id).await;
}

/// A button of an earlier request is still there when the run asks the next.
#[tokio::test]
async fn an_answer_counts_only_for_the_request_it_was_given_on() {
    let world = World::new();
    let ask = |id: &str| json!({"id": id, "type": "human_approval"});
    let run = world.run(json!([ask("one"), ask("two")])).await;
    let shown = |run: &Run| run.step_outputs["__interrupt__"][0]["request"].as_str().map(str::to_owned);
    let on = |request: Option<String>| Decision { request, ..decision() };
    let first = shown(&run);
    assert!(first.is_some());
    world.runs.approve(&SYSTEM, &run.id, on(first.clone())).await.unwrap();
    let run = world.settled(&run.id).await;
    assert_eq!((run.status, run.current_step.as_deref()), (RunStatus::WaitingApproval, Some("two")));

    let refused = world.runs.approve(&SYSTEM, &run.id, on(first.clone())).await.unwrap_err();
    assert!(matches!(&refused, Error::Conflict(why) if why.contains("not what the run asks now")), "{refused}");
    assert!(world.runs.reject(&SYSTEM, &run.id, on(first)).await.is_err());
    assert_eq!(world.get(&run.id).await.status, RunStatus::WaitingApproval);
    world.runs.approve(&SYSTEM, &run.id, on(shown(&run))).await.unwrap();
    assert_eq!(world.settled(&run.id).await.status, RunStatus::Completed);
}

#[tokio::test]
async fn nothing_but_its_user_starts_what_carrier_keeps_for_the_chat() {
    let world = World::new();
    let save = async |id: &str, managed_by: Option<&str>| {
        let steps = json!([{"id": "ok", "type": "human_approval"}]);
        world.save(json!({"id": id, "managed_by": managed_by, "owner_id": "eve", "steps": steps})).await;
    };
    let start = |id: &str| StartRun { workflow_id: id.into(), ..StartRun::default() };
    save("chat-work-1", Some("chat")).await;
    let unknown = Error::NotFound("Workflow 'chat-work-1' not found".into());
    assert_eq!(world.runs.start(start("chat-work-1")).await, Err(unknown.clone()));
    assert_eq!(world.runs.check("chat-work-1").await, Err(unknown));
    let by_hand = world.runs.start_as(&user("eve", &[Permission::Write]), start("chat-work-1")).await;
    assert!(matches!(by_hand, Err(Error::Forbidden(why)) if why.contains("started in the chat")));

    // Somebody's own, from before the id was reserved.
    save("chat-work-2", None).await;
    world.runs.start(start("chat-work-2")).await.unwrap();
}
