//! Planning, retries, questions and changes of the plan.

use carrier_core::model::{RunKind, RunStatus, StepStatus};
use carrier_core::ports::RunFilter;
use carrier_core::{json, Error, Value};
use carrier_dynamic::outcome::JobOutcome;
use carrier_dynamic::record::{CreatedBy, JobStatus};

use crate::support::*;

#[tokio::test]
async fn a_request_is_planned_executed_and_finished_by_the_model() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), code("b", &[]), check("test", &["a", "b"])]));
    world.model.will(finish());
    let run = world.run(json!({})).await;
    completed(&run);
    assert_eq!((world.workers.order()[2].as_str(), world.model.asked()), ("test", 2));
    let upstream = world.workers.input("test", 1)["upstream"].clone();
    assert_eq!(upstream["a"]["output"], json!({"summary": "a done"}));
    assert_eq!(upstream.as_object().unwrap().len(), 2);
    let summary = result(&run)["summary"].as_str().unwrap();
    assert!(summary.starts_with("all done\n\n- a (execution, coder): a done"), "{summary}");
    assert_eq!(record(&run).usage["total_tokens"], 30);

    // Every attempt is a run of its own.
    let filter =
        RunFilter { parent_run_id: Some(run.id.clone()), include_jobs: true, limit: 10, ..RunFilter::default() };
    let (children, _) = world.store.runs().list(&filter).await.unwrap();
    assert_eq!(children.len(), 3);
    let child = world.get(job_of(&run, "a").attempts[0].child_run_id.as_ref().unwrap()).await;
    assert_eq!((child.kind, child.status, child.graph_id.as_str()), (RunKind::Job, RunStatus::Completed, "wf"));
    assert_eq!((child.user_request.as_str(), &child.state["request"]), ("[a #1] a", &json!("do a")));
    assert_eq!(child.step_statuses["a"], StepStatus::Finished);
    assert_eq!(child.step_outputs["a"], json!({"summary": "a done"}));
}

#[tokio::test]
async fn the_model_plans_the_next_phase_from_what_was_found() {
    let world = World::new().await;
    let sources = json!({"datasources": ["crm"]});
    world.model.will(add(&[with(research("gather", &[]), sources.clone())]));
    world.model.will(add(&[with(code("build", &["gather"]), sources), check("test", &["build"])]));
    world.model.will(finish());
    completed(&world.run(json!({})).await);
    assert_eq!(world.workers.order(), ["gather", "build", "test"]);
    assert!(world.model.prompt(1).contains("gather done"));
    let build = world.workers.task("build", 1);
    let source = json!([{"source_id": "crm", "operations": ["get_account"], "description": "customer accounts"}]);
    assert_eq!(build.input["datasources"], source);
    assert_eq!(build.data_sources["crm"], ["get_account"]);
}

#[tokio::test]
async fn a_failed_job_is_retried_alone() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), code("b", &[])]));
    world.model.will(finish());
    world.workers.will("b", failed("pod crashed"));
    let run = world.run(json!({})).await;
    completed(&run);
    assert_eq!((world.workers.ran("a"), reasons(&run, "b")), (1, vec!["initial", "retry"]));
    assert!(world.workers.input("b", 2)["feedback"].as_str().unwrap().contains("pod crashed"));
    let failed = world.get(job_of(&run, "b").attempts[0].child_run_id.as_ref().unwrap()).await;
    assert_eq!((failed.status, &failed.state["error"]), (RunStatus::Failed, &json!("pod crashed")));
}

#[tokio::test]
async fn failures_beyond_the_retries_are_the_models_to_decide() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(json!({"kind": "fail", "text": "the coder cannot build it"}));
    (0..3).for_each(|_| world.workers.will("a", failed("boom")));
    let run = world.run(json!({"limits": {"max_retries": 2}})).await;
    assert_eq!((run.status, world.workers.ran("a")), (RunStatus::Failed, 3));
    assert_eq!(run.step_statuses[STEP], StepStatus::Failed);
    assert_eq!(record(&run).error.as_deref(), Some("the coder cannot build it"));
    assert_eq!(run.step_outputs[STEP][STEP]["error"], "the coder cannot build it");
    assert!(world.model.prompt(1).contains("boom"));
}

#[tokio::test]
async fn what_only_a_person_can_fix_ends_the_step_without_failing_it() {
    let no_reason = "the agent needs a person: no reason given";
    let cases = [
        ("grant Workflows write", json!({}), "grant Workflows write"),
        (no_reason, json!({"summary": "Node 22", "delegate": "Bump node:20 to node:22"}), "Bump node:20 to node:22"),
        (no_reason, json!({"summary": "CI pins Node 20", "delegate": "none"}), "CI pins Node 20"),
    ];
    for (error, output, expected) in cases {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[])]));
        world.workers.will(
            "a",
            JobOutcome {
                status: failed(error).status,
                error: Some(error.into()),
                needs_human: true,
                ..finished(output)
            },
        );
        let mapping = json!({"approved": "ok", "needs_human": "blocked", "needs_human_question": "question"});
        let run = world.run(json!({"output_mapping": mapping})).await;
        assert_eq!((run.status, world.workers.ran("a"), world.model.asked()), (RunStatus::Completed, 1, 1));
        assert_eq!((&run.state["ok"], &run.state["blocked"]), (&json!(false), &json!(true)));
        assert!(run.state["question"].as_str().unwrap().contains(expected), "{}", run.state["question"]);
        assert_eq!(result(&run)["status"], "needs_human");
    }
}

/// Nobody can act on a call for a person that says nothing.
#[tokio::test]
async fn a_call_for_a_person_without_a_reason_is_asked_again() {
    let silent = |output: Value| JobOutcome {
        status: failed("").status,
        error: Some("the agent needs a person: no reason given".into()),
        needs_human: true,
        ..finished(output)
    };
    let plan =
        |retries: u32| json!({"plan": [code("a", &[])], "automation": "bypass", "limits": {"max_retries": retries}});
    let world = World::new().await;
    world.workers.will("a", silent(json!({"summary": "n/a"})));
    let run = world.run(plan(2)).await;
    completed(&run);
    assert_eq!((reasons(&run, "a"), record(&run).needs_human), (vec!["initial", "retry"], false));
    assert!(world.workers.input("a", 2)["notes"].to_string().contains("gave no reason"));

    for (outputs, expected) in [
        ([json!({"result": "The runner is full."}), json!({"head_sha": "abc1234"})], "The runner is full."),
        ([json!({"result": "The runner is full."}), json!({})], "The runner is full."),
        ([json!({}), json!({})], "did not say why"),
    ] {
        let world = World::new().await;
        outputs.into_iter().for_each(|output| world.workers.will("a", silent(output)));
        let run = world.run(plan(1)).await;
        assert_eq!((run.status, world.workers.ran("a")), (RunStatus::Completed, 2));
        let result = result(&run);
        assert_eq!(result["status"], "needs_human");
        for text in ["needs_human_question", "explanation"] {
            assert!(result[text].as_str().unwrap().contains(expected), "{expected}: {result}");
        }
    }
}

#[tokio::test]
async fn a_question_in_the_result_is_answered_for_the_next_attempt() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[])]));
    world.model.will(add(&[research("ignores-it", &[])]));
    world.model.will(act("answer", "a", "postgres"));
    world.model.will(finish());
    world.workers.will("a", asks("which db?"));
    let run = world.run(json!({})).await;
    completed(&run);
    assert!(world.model.prompt(2).contains("job 'a' waits on its question"), "{}", world.model.prompt(2));
    let second = world.workers.task("a", 2);
    assert_eq!(second.input["clarification_context"], json!({"which db?": "postgres"}));
    // It goes on in the session it asked in.
    assert_eq!(second.checkpoint, Some(json!({"session": "s-1"})));
    assert_eq!(reasons(&run, "a"), ["initial", "answer"]);
}

#[tokio::test]
async fn a_working_agent_is_answered_while_it_and_others_work_on() {
    let world = World::new().await;
    world.workers.hold("a");
    world.model.will(add(&[code("a", &[]), code("b", &[])]));
    world.model.will(act("answer", "a", "spaces"));
    world.model.will(finish());
    let id = world.start(json!({})).await;
    world.started("a", 1).await;
    let child = world.workers.task("a", 1).run_id;
    world.ask(&child, "tabs or spaces?").await;
    eventually("the answer is delivered", || async {
        world.get(&child).await.state.get("_pending_answer") == Some(&json!("spaces"))
    })
    .await;
    assert!(!world.get(&child).await.state.contains_key("_pending_question"));
    assert!(world.model.prompt(1).contains("tabs or spaces?"));
    world.workers.release("a");
    let run = world.settled(&id).await;
    completed(&run);
    assert_eq!(world.workers.ran("a"), 1);
    assert!(job_of(&run, "a").notes.iter().any(|n| n.text.contains("spaces")));
}

#[tokio::test]
async fn the_model_removes_a_job_that_runs() {
    let world = World::new().await;
    world.workers.hold("slow");
    world.model.will(add(&[code("a", &[]), code("slow", &[]), check("test", &["a"])]));
    world.model.will(json!([
        {"kind": "remove", "job_ids": ["slow"], "text": "abandoned"},
        {"kind": "rewind", "job_ids": ["test", "a"], "text": "use the other approach"},
    ]));
    world.model.will(finish());
    world.workers.will("test", failed("infra crash"));
    let run = world.run(json!({"limits": {"max_retries": 0}})).await;
    completed(&run);
    let slow = job_of(&run, "slow");
    assert_eq!((slow.status, world.workers.ran("a")), (JobStatus::Removed, 2));
    let child = slow.attempts[0].child_run_id.clone().unwrap();
    assert_eq!(world.get(&child).await.status, RunStatus::Cancelled);
    assert!(world.workers.stopped.lock().unwrap().contains(&child));
    assert!(world.workers.ended.lock().unwrap().contains(&(child, RunStatus::Cancelled)));
    assert!(result(&run)["jobs"].get("slow").is_none());
}

#[tokio::test]
async fn a_message_reaches_the_working_agent_or_its_next_attempt() {
    // `restart`: what the message asks for. Read messages need no new attempt.
    for (restart, read, expected) in [
        (false, true, vec!["initial"]),
        (false, false, vec!["initial", "message"]),
        (true, false, vec!["initial", "restart"]),
    ] {
        let world = World::new().await;
        world.workers.hold("a");
        world.model.will(add(&[code("a", &[]), code("other", &[])]));
        world.model.will(json!([
            {"kind": "rewind", "job_ids": ["other"], "text": "try again"},
            {"kind": "message", "job_id": "a", "text": "also cover B", "restart": restart},
        ]));
        world.model.will(finish());
        world.workers.will("other", failed("infra error"));
        let id = world.start(json!({"limits": {"max_retries": 0}})).await;
        world.started("other", 2).await;
        if !restart {
            let child = world.workers.task("a", 1).run_id;
            eventually("it is told", || async { world.workers.told.lock().unwrap().contains_key(&child) }).await;
            if read {
                assert_eq!(world.workers.told.lock().unwrap().remove(&child).unwrap(), ["also cover B"]);
            }
        }
        world.workers.release("a");
        let run = world.settled(&id).await;
        completed(&run);
        assert_eq!(reasons(&run, "a"), expected);
        if !read {
            assert!(world.workers.input("a", 2)["feedback"].as_str().unwrap().contains("also cover B"));
        }
    }
}

#[tokio::test]
async fn the_model_goes_back_as_far_as_it_wants() {
    let world = World::new().await;
    world.model.will(add(&[research("find", &[]), code("a", &["find"]), check("test", &["a"])]));
    world.model.will(json!({"kind": "rewind", "job_ids": ["find", "a"], "text": "Find out how X streams."}));
    world.model.will(finish());
    world.workers.will("a", finished(json!({"summary": "stuck", "delegate": "how does X stream?"})));
    let run = world.run(json!({})).await;
    completed(&run);
    assert_eq!(world.workers.order(), ["find", "a", "find", "a", "test"]);
    assert!(world.workers.input("find", 2)["feedback"].as_str().unwrap().contains("how X streams"));
    assert_eq!(record(&run).rearrangements, 1);
}

#[tokio::test]
async fn the_budget_for_changes_ends_in_a_question_or_a_failure() {
    let rewind = json!({"kind": "rewind", "job_ids": ["a"], "text": "again"});
    for automation in ["auto", "bypass"] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[])]));
        world.model.will(rewind.clone());
        world.model.will(rewind.clone());
        (0..2).for_each(|_| world.workers.will("a", failed("infra error")));
        let limits = json!({"max_rearrangements": 1, "max_retries": 0});
        let run = world.run(json!({"automation": automation, "limits": limits})).await;
        if automation == "bypass" {
            assert_eq!(run.status, RunStatus::Failed);
            assert!(record(&run).error.unwrap().contains("rearrangement budget"));
        } else {
            assert_eq!(run.status, RunStatus::WaitingApproval);
            assert_eq!(json!(record(&run).open_decisions().next().unwrap().kind), "escalation");
            world.model.will(finish());
            completed(&world.approve(&run.id).await);
        }
    }
}

#[tokio::test]
async fn an_authored_plan_runs_without_the_model() {
    let world = World::new().await;
    world.workers.will("test", finished(json!({"verdict": "fail", "feedback": "rename it"})));
    let plan = json!([code("a", &[]), check("test", &["a"])]);
    let run = world.run(json!({"automation": "plan", "plan": plan})).await;
    completed(&run);
    assert_eq!(
        (world.workers.order(), world.model.asked()),
        (["a", "test", "a", "test"].map(String::from).to_vec(), 0)
    );
    assert!(record(&run).jobs.iter().all(|j| j.created_by == CreatedBy::Author));
}

#[tokio::test]
async fn a_long_chain_runs_to_its_end() {
    let world = World::new().await;
    let ids: Vec<String> = (0..40).map(|n| format!("j{n}")).collect();
    let plan: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(n, id)| code(id, &ids[n.saturating_sub(1)..n].iter().map(String::as_str).collect::<Vec<_>>()))
        .collect();
    let slots = json!({"execution": {"min": 0, "max": 50}});
    let run = world.run(json!({"plan": plan, "jobs": slots, "limits": {"max_total_jobs": 60}})).await;
    completed(&run);
    assert_eq!(world.workers.order(), ids);
}

#[tokio::test]
async fn an_answer_is_repaired() {
    let bad = add(&[with(code("a", &[]), json!({"datasources": ["billing"]}))]);
    let world = World::new().await;
    world.model.will(bad);
    world.model.will(add(&[code("a", &[])]));
    world.model.will(finish());
    completed(&world.run(json!({})).await);
    assert!(world.model.prompt(0).contains("Data sources you may grant:\n- crm: operations get_account"));
    assert!(world.model.prompt(1).contains("data source 'billing' is not enabled"));
    assert!(world.model.prompt(2).contains("- a [execution] agent=coder status=finished"));
    // Where a provider can, it holds the model to the form.
    let schemas = world.model.schemas.lock().unwrap();
    assert!(schemas.iter().all(|schema| schema.as_ref().is_some_and(|s| s["type"] == "object")));
}

#[tokio::test]
async fn malformed_answers_are_asked_for_again_later_and_never_a_persons_business() {
    for automation in ["auto", "bypass"] {
        // Two whole decisions without JSON, then one that works.
        let world = World::new().await;
        (0..6).for_each(|_| world.model.will(json!("{\"summary\": \"cut o")));
        world.model.will(add(&[code("a", &[])]));
        world.model.will(finish());
        let run = world.run(json!({"automation": automation})).await;
        completed(&run);
        let record = record(&run);
        assert_eq!((world.model.asked(), record.needs_human, record.meta_failures), (8, false, 0));
        assert_eq!(record.events.iter().filter(|e| e.kind == "meta_retry").count(), 2);

        // Never one that works: three answers each time, four times.
        let world = World::new().await;
        (0..12).for_each(|_| world.model.will(json!("no idea")));
        let run = world.run(json!({"automation": automation})).await;
        let record = self::record(&run);
        assert_eq!((run.status, record.status.name(), record.needs_human), (RunStatus::Failed, "failed", false));
        let error = record.error.unwrap();
        assert!(error.contains("no usable decision 4 times in a row") && error.contains("not valid JSON"), "{error}");
        assert_eq!(world.model.asked(), 12);
    }
}

#[tokio::test]
async fn jobs_work_on_while_the_model_talks_nonsense() {
    let world = World::new().await;
    world.workers.hold("slow");
    world.model.will(add(&[code("a", &[]), code("slow", &[]), check("test", &["slow"])]));
    (0..3).for_each(|_| world.model.will(json!("hm")));
    world.model.will(act("answer", "a", "postgres"));
    world.model.will(finish());
    world.workers.will("a", asks("which db?"));
    let id = world.start(json!({})).await;
    world.started("a", 2).await;
    world.workers.release("slow");
    let run = world.settled(&id).await;
    completed(&run);
    assert_eq!((world.workers.ran("slow"), world.workers.ran("test")), (1, 1));
}

#[tokio::test]
async fn a_provider_that_refuses_the_schema_is_asked_without_one() {
    let world = World::new().await;
    world.model.breaks(Error::Invalid("response_format is not supported".into()));
    world.model.will(add(&[code("a", &[])]));
    // An answer that is lost says nothing about the next one.
    world.model.breaks(Error::Unavailable("the answer did not match the schema".into()));
    world.model.will(finish());
    completed(&world.run(json!({})).await);
    let schemas: Vec<bool> = world.model.schemas.lock().unwrap().iter().map(Option::is_some).collect();
    assert_eq!(schemas, [true, false, true, true]);
}

#[tokio::test]
async fn an_agent_missing_from_the_pool_fails_the_step() {
    let world = World::new().await;
    let run = world.run(json!({"agent_pool": [{"agent_id": "ghost"}]})).await;
    assert_eq!(run.status, RunStatus::Failed);
    let error = run.state["error"].as_str().unwrap();
    assert!(error.contains("dynamic step 'orchestrator': agent 'ghost' in the pool does not exist"), "{error}");
}

#[tokio::test]
async fn a_loop_back_to_the_step_is_new_work() {
    let world = World::new().await;
    for _ in 0..2 {
        world.model.will(add(&[code("a", &[])]));
        world.model.will(finish());
    }
    let again = step(json!({"id": "again", "plan": [code("x", &[])], "next": STEP, "automation": "auto"}));
    let first = step(json!({"routes": [{"when": "again", "next": "END"}, {"next": "again"}]}));
    let id = world.start_all(json!([first, again]), json!({})).await;
    let run = world.settled(&id).await;
    completed(&run);
    assert_eq!(world.workers.order(), ["a", "x", "a"]);
}

/// The step ended, so what a validator said then is about the work of then.
#[tokio::test]
async fn a_loop_back_after_a_person_was_needed_is_new_work() {
    let world = World::new().await;
    let plan = json!([check("qa", &[]), check("bugs", &[])]);
    world.workers.will("qa", finished(json!({"verdict": "fail", "feedback": "broken", "handback_to": []})));
    world.workers.will("qa", finished(json!({"verdict": "fail", "feedback": "still broken", "handback_to": []})));
    let first = step(json!({"automation": "bypass", "plan": plan,
                            "routes": [{"when": "again", "next": "END"}, {"next": "again"}]}));
    let again = step(json!({"id": "again", "plan": [code("x", &[])], "next": STEP, "automation": "auto"}));
    let id = world.start_all(json!([first, again]), json!({})).await;
    let run = world.settled(&id).await;
    assert_eq!((run.status, &result(&run)["status"]), (RunStatus::Completed, &json!("needs_human")));
    assert_eq!((world.workers.ran("qa"), world.workers.ran("bugs")), (2, 2));
    assert_eq!(result(&run)["jobs"]["qa"]["output"]["feedback"], "still broken");
    assert_eq!(result(&run)["approved"], false);
}

#[tokio::test]
async fn nothing_is_finished_by_the_decision_that_begins_it() {
    let world = World::new().await;
    world.model.will(json!([add(&[code("a", &[])]), finish()]));
    world.model.will(add(&[code("a", &[])]));
    world.model.will(json!([act("rewind", "a", "once more"), finish()]));
    world.model.will(json!([with(act("update_job", "a", ""), json!({"changes": {"prompt": "better"}})), finish()]));
    world.model.will(finish());
    let run = world.run(json!({})).await;
    completed(&run);
    assert_eq!((world.workers.ran("a"), world.model.asked()), (1, 5));
    assert_eq!(result(&run)["jobs"]["a"]["output"]["summary"], "a done");
    for (next, name) in [(1, "add_jobs"), (3, "rewind"), (4, "update_job")] {
        let prompt = world.model.prompt(next);
        assert!(prompt.contains(&format!("nothing would come of {name}")), "{prompt}");
    }
}

#[tokio::test]
async fn a_malformed_change_of_a_job_is_sent_back_to_the_model() {
    let update = |changes: Value| with(act("update_job", "b", ""), json!({ "changes": changes }));
    for changes in [json!({"status": "finished"}), json!({"depends_on": 5}), json!({"depends_on": ["ghost"]})] {
        let world = World::new().await;
        world.model.will(add(&[code("a", &[]), code("b", &["a"])]));
        world.model.will(update(changes.clone()));
        world.model.will(json!([
            {"kind": "update_job", "job_id": "b", "changes": {"prompt": "do it without a", "depends_on": []}},
            {"kind": "remove", "job_ids": ["a"], "text": "not needed"},
        ]));
        world.model.will(finish());
        world.workers.will("a", failed("boom"));
        let run = world.run(json!({"limits": {"max_retries": 0}})).await;
        completed(&run);
        assert_eq!(world.workers.order(), ["a", "b"], "{changes}");
        assert_eq!(world.workers.input("b", 1)["task"], "do it without a");
    }
}
