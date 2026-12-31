//! The token budget of a pull request, over runs.

use carrier_core::json;
use carrier_core::model::{Run, RunStatus};
use carrier_dynamic::ledger::TokenEntry;
use carrier_dynamic::record::JobStatus;

use crate::database::{on_each_database, Database};
use crate::support::*;

on_each_database!(
    a_budget_counts_over_the_runs_of_a_pull_request,
    a_working_agent_is_stopped_at_the_budget,
    a_person_can_allow_more
);

async fn world(database: &Database) -> World {
    let world = World::on(database.open().await, "a");
    world.prepare().await;
    world
}

async fn run_for(world: &World, pull: u64, more: carrier_core::Value) -> Run {
    let steps = json!([step(with(json!({"automation": "bypass"}), more))]);
    let trigger = json!({"repo": "o/r", "pr_number": pull});
    let id = world.start_with(steps, json!({"fail_on_quota": false}), trigger).await;
    world.settled(&id).await
}

fn over(run: &Run) -> String {
    assert_eq!((run.status, &result(run)["status"]), (RunStatus::Completed, &json!("needs_human")));
    assert_eq!((&result(run)["budget_exceeded"], &result(run)["approved"]), (&json!(true), &json!(false)));
    result(run)["needs_human_question"].as_str().unwrap().to_owned()
}

async fn a_budget_counts_over_the_runs_of_a_pull_request(database: Database) {
    let first = world(&database).await;
    let done = json!({"summary": "v"});
    first.workers.will("a", using("a", done.clone(), 600));
    let plan = json!({"plan": [code("a", &[])], "limits": {"token_budget": 1000}});
    let run = run_for(&first, 7, plan.clone()).await;
    completed(&run);
    let used = json!({"input": 599, "cached_input": 0, "output": 1, "total": 600});
    assert_eq!((&result(&run)["tokens_used"], &result(&run)["token_budget"]), (&used, &json!(1000)));
    assert_eq!((&result(&run)["budget_exceeded"], &result(&run)["usage_unknown_jobs"]), (&json!(false), &json!([])));

    // Another process, another run: the count goes on.
    let second = World::on(database.open().await, "b");
    second.workers.will("a", using("a", done.clone(), 500));
    let more = with(plan.clone(), json!({"plan": [code("a", &[]), code("b", &["a"])]}));
    let question = over(&run_for(&second, 7, more).await);
    assert!(question.contains("1100") && question.contains("1000") && question.contains("o/r#7"), "{question}");
    assert_eq!(second.workers.order(), ["a"]);

    // Nothing starts any more, and the meta-agent is not asked either.
    over(&run_for(&second, 7, plan.clone()).await);
    over(&run_for(&second, 7, json!({"limits": {"token_budget": 1000}})).await);
    assert_eq!((second.workers.order().len(), second.model.asked()), (1, 0));

    // Another pull request has a budget of its own.
    second.workers.will("a", using("a", done, 600));
    completed(&run_for(&second, 8, plan).await);
}

async fn a_working_agent_is_stopped_at_the_budget(database: Database) {
    let world = world(&database).await;
    world.workers.hold("a");
    let more = json!({"plan": [code("a", &[]), code("b", &["a"])], "limits": {"token_budget": 1000}});
    let id = world.start(more).await;
    world.started("a", 1).await;
    let child = world.workers.task("a", 1).run_id;
    for total in [400, 1200] {
        let live = json!({"state._live_token_usage_a": {"input_tokens": total, "output_tokens": 0}});
        world.store.runs().patch(&child, live.as_object().unwrap().clone()).await.unwrap();
        if total == 400 {
            let entries = world.store.repository::<TokenEntry>();
            eventually("it is counted", || async {
                entries.get(&child).await.unwrap().is_some_and(|entry| entry.tokens.total() == 400)
            })
            .await;
        }
    }
    let run = world.settled(&id).await;
    over(&run);
    assert_eq!((job_of(&run, "a").status, world.workers.ran("b")), (JobStatus::Cancelled, 0));
    assert_eq!(world.get(&child).await.status, RunStatus::Cancelled);
    // What it used since its last report is not known.
    assert_eq!(
        (&result(&run)["tokens_used"]["total"], &result(&run)["usage_unknown_jobs"]),
        (&json!(1200), &json!(["a"]))
    );
}

#[tokio::test]
async fn every_attempt_and_the_model_count() {
    let world = World::new().await;
    world.model.will(add(&[code("a", &[]), code("silent", &[])]));
    world.model.will(finish());
    let mut broken = using("a", json!({}), 100);
    broken = carrier_dynamic::outcome::JobOutcome { output: broken.output, ..failed("boom") };
    world.workers.will("a", broken);
    world.workers.will("a", using("a", json!({"summary": "v"}), 200));
    let run = world.run(json!({})).await;
    completed(&run);
    // 15 for each of two answers of the model.
    assert_eq!(result(&run)["tokens_used"]["total"], 330);
    assert_eq!(
        (&result(&run)["token_budget"], &result(&run)["usage_unknown_jobs"]),
        (&json!(null), &json!(["silent"]))
    );
    let entries = world.store.repository::<TokenEntry>().list().await.unwrap();
    assert_eq!((entries.len(), entries.iter().filter(|e| e.job_id.is_none()).count()), (5, 2));
}

async fn a_person_can_allow_more(database: Database) {
    let world = world(&database).await;
    let plan = json!([code("a", &[]), code("b", &["a"]), code("c", &["b"])]);
    let limits = json!({"token_budget": 1000, "ask_for_tokens": true});
    for job in ["a", "b"] {
        world.workers.will(job, using(job, json!({"summary": "v"}), 1100));
    }
    let run = run_for(&world, 7, json!({"plan": plan, "limits": limits})).await;
    assert_eq!((run.status, world.workers.order()), (RunStatus::WaitingApproval, vec!["a".to_owned()]));
    let asked = record(&run).open_decisions().next().unwrap().clone();
    assert_eq!((asked.kind.name(), &asked.payload["tokens"]), ("stuck", &json!(600)));
    let solution = asked.payload["solution"]["solution"].as_str().unwrap();
    assert!(solution.contains("600") && solution.contains("o/r#7"), "{solution}");

    // 1000 and 600 are allowed now, and 2200 used.
    let run = world.approve(&run.id).await;
    assert_eq!((run.status, world.workers.order().len()), (RunStatus::WaitingApproval, 2));
    let run = world.decide(&run.id, false, Default::default()).await;
    assert!(over(&run).contains("2200"));
    assert_eq!(world.workers.order().len(), 2);
}
