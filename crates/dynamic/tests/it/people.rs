//! What a person decides.

use carrier_core::interrupt::Decision;
use carrier_core::json;
use carrier_core::model::{Run, RunStatus, StepStatus};
use carrier_dynamic::record::CreatedBy;

use crate::support::*;

fn saying(reason: &str) -> Decision {
    Decision { reason: Some(reason.into()), approver_name: Some("ann".into()), ..Decision::default() }
}

fn correcting(corrections: carrier_core::Value) -> Decision {
    Decision { corrections: corrections.as_object().unwrap().clone(), ..Decision::default() }
}

#[tokio::test]
async fn a_plan_waits_for_approval_and_a_rejection_is_an_instruction() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(add(&[code("b", &[]), code("c", &[])]));
    world.model.will(finish());
    let run = world.run(json!({"automation": "plan", "slack_notifications": true})).await;
    assert_eq!((run.status, run.step_statuses[STEP]), (RunStatus::WaitingApproval, StepStatus::WaitingApproval));
    assert!(world.workers.order().is_empty());
    let open = &run.dynamic[STEP]["decisions"][0];
    let payload = json!({
        "type": "dynamic_approval", "step_id": STEP, "automation": "plan", "decisions": [open],
        "plan": "[plan] scripted",
    });
    assert_eq!(run.step_outputs["__interrupt__"][0]["value"], payload);

    let run = world.decide(&run.id, false, saying("split it")).await;
    assert_eq!(run.status, RunStatus::WaitingApproval);
    assert!(world.model.prompt(1).contains("split it"));
    let run = world.decide(&run.id, true, saying("fine")).await;
    completed(&run);
    assert_eq!(world.workers.ran("a") + world.workers.ran("b") + world.workers.ran("c"), 2);
    let history = run.state["approval_history"].as_array().unwrap();
    let seen: Vec<_> = history.iter().map(|h| (&h["step_id"], &h["approved"], &h["reason"])).collect();
    assert_eq!(json!(seen), json!([[STEP, false, "split it"], [STEP, true, "fine"]]));
    // Each gate is a message of its own.
    assert_eq!(world.chat.posted.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn only_an_approval_takes_a_login() {
    let needs_login = |run: &Run| run.step_outputs["__interrupt__"][0]["value"].get("login_required").cloned();
    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(act("ask_human", "a", "Which customer is this for?"));
    world.workers.will("a", asks("which customer?"));
    let run = world.run(json!({"login_required": true})).await;
    assert_eq!((run.status, needs_login(&run)), (RunStatus::WaitingApproval, None));

    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    let run = world.run(json!({"automation": "plan", "login_required": true})).await;
    assert_eq!((run.status, needs_login(&run)), (RunStatus::WaitingApproval, Some(json!(true))));
}

#[tokio::test]
async fn too_many_rejections_fail_the_step() {
    let world = World::new().await;
    (0..2).for_each(|_| world.model.will(add(&[code("a", &[])])));
    let run = world.run(json!({"automation": "plan", "limits": {"max_replans": 1}})).await;
    world.decide(&run.id, false, saying("no")).await;
    let run = world.decide(&run.id, false, saying("still no")).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(record(&run).error.unwrap(), "decision rejected 2 times; last reason: still no");
}

#[tokio::test]
async fn an_edited_plan_is_followed_if_it_is_valid() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(finish());
    let run = world.run(json!({"automation": "plan"})).await;
    let run = world.decide(&run.id, true, correcting(json!({"jobs": [code("mine", &[])]}))).await;
    completed(&run);
    assert_eq!((world.workers.order(), job_of(&run, "mine").created_by), (vec!["mine".into()], CreatedBy::Human));

    for (jobs, expected) in [
        (json!([job("mine", "execution", "ghost", &[])]), "the edited plan breaks the rules"),
        (json!([{"id": "mine"}]), "the edited plan cannot be read"),
    ] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[])]));
        world.model.will(add(&[code("b", &[])]));
        let run = world.run(json!({"automation": "plan"})).await;
        let run = world.decide(&run.id, true, correcting(json!({"jobs": jobs}))).await;
        assert_eq!((run.status, world.workers.order().len()), (RunStatus::WaitingApproval, 0));
        assert!(world.model.prompt(1).contains(expected), "{}", world.model.prompt(1));
    }
}

#[tokio::test]
async fn a_person_answers_for_the_model() {
    let answers = correcting(json!({"answers": {"customer": "ACME"}}));
    for (approved, decision, expected) in
        [(true, answers, json!({"customer": "ACME"})), (true, saying("ACME"), json!({"which customer?": "ACME"}))]
    {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[])]));
        world.model.will(act("ask_human", "a", "Which customer is this for?"));
        world.model.will(finish());
        world.workers.will("a", asks("which customer?"));
        let run = world.run(json!({})).await;
        assert_eq!(run.status, RunStatus::WaitingApproval);
        let question = record(&run).open_decisions().next().unwrap().payload.clone();
        assert_eq!(json!(question), json!({"question": "Which customer is this for?", "job_id": "a"}));
        completed(&world.decide(&run.id, approved, decision).await);
        assert_eq!(world.workers.input("a", 2)["clarification_context"], expected);
    }
}

#[tokio::test]
async fn ask_mode_asks_about_changes_too() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), check("test", &["a"])]));
    world.model.will(json!({"kind": "rewind", "job_ids": ["a"], "text": "fix it"}));
    world.model.will(finish());
    world.workers.will("a", failed("crash"));
    let run = world.run(json!({"automation": "ask", "limits": {"max_retries": 0}})).await;
    let run = world.approve(&run.id).await;
    assert_eq!(json!(record(&run).open_decisions().next().unwrap().kind), "rearrange");
    completed(&world.approve(&run.id).await);
}

#[tokio::test]
async fn jobs_work_on_while_a_person_thinks() {
    let world = World::new().await;
    world.workers.hold("slow");
    world.model.will(add(&[code("a", &[]), code("slow", &[]), check("test", &["slow"])]));
    world.model.will(act("ask_human", "a", "Which customer?"));
    world.model.will(finish());
    world.workers.will("a", asks("which?"));
    let run = world.run(json!({})).await;
    assert_eq!(run.status, RunStatus::WaitingApproval);
    let child = world.workers.task("slow", 1).run_id;
    world.workers.release("slow");
    eventually("slow has ended", || async { world.get(&child).await.status == RunStatus::Completed }).await;
    // Its result waits for the person, who is still being asked the same.
    assert_eq!(world.get(&run.id).await.status, RunStatus::WaitingApproval);
    completed(&world.decide(&run.id, true, saying("ACME")).await);
    assert_eq!((world.workers.ran("slow"), world.workers.ran("test")), (1, 1));
}
