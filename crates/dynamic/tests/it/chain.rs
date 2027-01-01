//! A weaker agent looks first, a stronger one checks what it found and decides.

use carrier_core::interrupt::Decision;
use carrier_core::model::RunStatus;
use carrier_core::{json, Value};
use carrier_dynamic::DynamicConfig;

use crate::support::*;

/// `scout` before `qa`, and both after `a` when there is one.
fn chain(with_coder: bool, scout: Value) -> Value {
    let after: &[&str] = if with_coder { &["a"] } else { &[] };
    let qa: Vec<&str> = after.iter().copied().chain(["scout"]).collect();
    let mut plan = vec![with(research("scout", after), scout), check("qa", &qa)];
    if with_coder {
        plan.insert(0, code("a", &[]));
    }
    json!({"plan": plan, "automation": "bypass", "limits": {"max_retries": 0}})
}

fn passes() -> carrier_dynamic::outcome::JobOutcome {
    finished(json!({"verdict": "pass", "summary": "fine"}))
}

#[tokio::test]
async fn the_second_gets_what_the_first_found_and_decides_alone() {
    let world = World::new().await;
    // It has no say, whatever it returns.
    world.workers.will("scout", finished(json!({"summary": "a.py:1 is wrong", "verdict": "fail"})));
    world.workers.will("qa", passes());
    let run = world.run(chain(false, json!({}))).await;
    completed(&run);
    assert_eq!(world.workers.order(), ["scout", "qa"]);
    assert_eq!(world.workers.input("qa", 1)["upstream"]["scout"]["output"]["summary"], "a.py:1 is wrong");
    assert_eq!(result(&run)["approved"], true);
}

#[tokio::test]
async fn both_look_again_at_reworked_code() {
    let world = World::new().await;
    world.workers.will("qa", finished(json!({"verdict": "fail", "feedback": "a.py:1 is wrong"})));
    world.workers.will("qa", passes());
    completed(&world.run(chain(true, json!({"optional": true}))).await);
    assert_eq!(world.workers.order(), ["a", "scout", "qa", "a", "scout", "qa"]);
}

#[tokio::test]
async fn the_work_goes_on_without_an_optional_job() {
    let blocked = carrier_dynamic::outcome::JobOutcome { needs_human: true, ..failed("no permission") };
    let wants_help = finished(json!({"summary": "found it", "delegate": "which database?"}));
    for (outcome, status) in [
        (failed("crashed"), "skipped"),
        (blocked.clone(), "skipped"),
        (asks("which one?"), "skipped"),
        (wants_help, "finished"),
    ] {
        let world = World::new().await;
        world.workers.will("scout", outcome);
        world.workers.will("qa", passes());
        let run = world.run(chain(false, json!({"optional": true}))).await;
        completed(&run);
        let result = result(&run);
        assert_eq!((&result["jobs"]["scout"]["status"], &result["approved"]), (&json!(status), &json!(true)));
        let upstream = &world.workers.input("qa", 1)["upstream"]["scout"];
        assert_eq!(upstream["missing"].is_string(), status == "skipped", "{upstream}");
    }
    // Without `optional` it ends the step, as for any other job.
    let world = World::new().await;
    world.workers.will("scout", blocked);
    let run = world.run(chain(false, json!({}))).await;
    assert_eq!((world.workers.ran("qa"), &result(&run)["needs_human"]), (0, &json!(true)));
}

/// What it said about the code before is not about the code of now.
#[tokio::test]
async fn an_outdated_answer_does_not_stand_in_for_a_missing_one() {
    let world = World::new().await;
    world.workers.will("scout", finished(json!({"summary": "a.py:1 is wrong"})));
    world.workers.will("scout", failed("crashed"));
    world.workers.will("qa", finished(json!({"verdict": "fail", "feedback": "a.py:1 is wrong"})));
    world.workers.will("qa", passes());
    completed(&world.run(chain(true, json!({"optional": true}))).await);
    let upstream = &world.workers.input("qa", 2)["upstream"]["scout"];
    assert!(upstream["output"].is_null() && upstream["missing"].is_string(), "{upstream}");
}

async fn looked(world: &World, look: Value) -> carrier_core::model::Run {
    let scout = json!({"when": "trigger_payload['changes_code'] != False"});
    let id = world.start_with(json!([step(chain(true, scout))]), json!({}), look).await;
    world.settled(&id).await
}

#[tokio::test]
async fn a_job_whose_condition_does_not_hold_is_left_out() {
    for (look, order) in [
        (json!({"changes_code": false}), vec!["a", "qa"]),
        (json!({"changes_code": true}), vec!["a", "scout", "qa"]),
        // Unknown.
        (json!({}), vec!["a", "scout", "qa"]),
    ] {
        let world = World::new().await;
        world.workers.will("qa", passes());
        completed(&looked(&world, look.clone()).await);
        assert_eq!(world.workers.order(), order, "{look}");
        // It still waits for the work it checks.
        assert!(world.workers.input("qa", 1)["upstream"]["a"].is_object());
    }
}

#[tokio::test]
async fn a_plan_nobody_works_on_is_no_success() {
    let world = World::new().await;
    let plan = json!([with(research("scout", &[]), json!({"when": "1 == 2"}))]);
    let run = world.run(json!({"plan": plan, "automation": "bypass"})).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.state["error"].as_str().unwrap().contains("no job is left"), "{}", run.state["error"]);
}

#[test]
fn a_check_can_be_neither_optional_nor_conditional() {
    for (job, why) in [
        (with(check("qa", &[]), json!({"optional": true})), "did not happen"),
        (with(check("qa", &[]), json!({"when": "a"})), "did not happen"),
        (with(research("scout", &[]), json!({"when": "a =="})), "when"),
    ] {
        let step = step(json!({"plan": [job]}));
        let refused = DynamicConfig::of(&serde_json::from_value(step).unwrap()).unwrap_err();
        assert!(refused.to_string().contains(why), "{refused}");
    }
}

/// With `ask_when_stuck` the step waits for the answer instead of ending.
#[tokio::test]
async fn a_stuck_job_goes_on_with_what_a_person_agreed_to() {
    let solution = json!({"do_first": "Add the key", "solution": "Use it", "then": "Tests"});
    let blocked = || carrier_dynamic::outcome::JobOutcome {
        needs_human: true,
        output: json!({"proposed_solution": solution.clone()}).as_object().cloned(),
        ..failed("no key")
    };
    let more = json!({"plan": [code("a", &[])], "automation": "bypass", "ask_when_stuck": true});
    for approved in [true, false] {
        let world = World::new().await;
        world.workers.will("a", blocked());
        let run = world.run(more.clone()).await;
        assert_eq!(run.status, RunStatus::WaitingApproval);
        let asked = record(&run).open_decisions().next().unwrap().clone();
        assert_eq!((asked.kind.name(), &asked.payload["solution"]), ("stuck", &solution));
        let reason = Some("it is there".to_owned());
        let run = world.decide(&run.id, approved, Decision { reason, ..Decision::default() }).await;
        if approved {
            completed(&run);
            let notes = world.workers.input("a", 2)["notes"].to_string();
            assert!(notes.contains("Use it") && notes.contains("it is there"), "{notes}");
            assert_eq!(result(&run)["needs_human"], json!(null));
        } else {
            assert_eq!((&result(&run)["needs_human"], world.workers.ran("a")), (&json!(true), 1));
            assert_eq!(result(&run)["needs_human_solution"], solution);
        }
    }
    // Without the option the solution is part of the result.
    let world = World::new().await;
    world.workers.will("a", blocked());
    let run = world.run(with(more, json!({"ask_when_stuck": false}))).await;
    assert_eq!((&result(&run)["status"], &result(&run)["needs_human_solution"]), (&json!("needs_human"), &solution));
}

/// Agents are asked for a solution only where somebody does something with it.
#[tokio::test]
async fn a_solution_is_asked_for_only_when_it_is_used() {
    let uses = json!({"output_mapping": {"needs_human_solution": "solution"}});
    for (more, wanted) in [(json!({}), false), (json!({"ask_when_stuck": true}), true), (uses, true)] {
        let world = World::new().await;
        completed(&world.run(with(json!({"plan": [code("a", &[])], "automation": "bypass"}), more)).await);
        let told = world.workers.input("a", 1)["instructions"].as_str().unwrap().contains("proposed_solution");
        let returns = json!(world.workers.task("a", 1).step).to_string().contains("proposed_solution");
        assert_eq!((told, returns), (wanted, wanted));
    }
}

/// Validators that never agree get another round when a person wants one.
#[tokio::test]
async fn a_person_can_grant_another_review() {
    let world = World::new().await;
    let fails = || finished(json!({"verdict": "fail", "feedback": "off by one", "handback_to": ["a"]}));
    (0..2).for_each(|_| world.workers.will("qa", fails()));
    let plan = json!([code("a", &[]), check("qa", &["a"])]);
    let limits = json!({"max_review_rounds": 1});
    let more = json!({"plan": plan, "automation": "bypass", "ask_when_stuck": true, "limits": limits});
    let run = world.run(more).await;
    assert_eq!((run.status, world.workers.ran("a")), (RunStatus::WaitingApproval, 2));
    let reason = Some("count from one".to_owned());
    let run = world.decide(&run.id, true, Decision { reason, ..Decision::default() }).await;
    completed(&run);
    let notes = world.workers.input("a", 3)["notes"].to_string();
    assert!(notes.contains("count from one") && notes.contains("off by one"), "{notes}");
    assert_eq!((world.workers.ran("a"), world.workers.ran("qa")), (3, 3));
}
