//! Pools that ask for roles, and jobs that look something up for another.

use carrier_core::model::{AgentDefinition, RunStatus};
use carrier_core::{json, Value};

use crate::support::*;

async fn store(world: &World, agent: Value) {
    let agent: AgentDefinition = serde_json::from_value(agent).unwrap();
    world.store.repository::<AgentDefinition>().put(&agent).await.unwrap();
}

/// Only what the integration shipped.
async fn shipped() -> World {
    let world = World::on(carrier_store::Store::memory(), "a");
    for role in ["coder", "reviewer"] {
        let id = format!("github-{role}");
        store(&world, json!({"id": id, "roles": [role], "managed_by": "integration:github"})).await;
    }
    world
}

fn review(more: Value) -> Value {
    let base = json!({
        "agent_pool": [
            {"agent_id": "github-reviewer", "role": ["reviewer", "tester"], "categories": ["validation"]},
            {"role": "researcher", "optional": true, "categories": ["planning"]},
        ],
        "plan": [{
            "id": "review", "category": "validation", "agent_id": "github-reviewer", "prompt": "Review it.",
            "helper": "researcher",
        }],
        "default_agent": false,
        "automation": "bypass",
    });
    with(base, more)
}

fn wants(what: &str) -> carrier_dynamic::outcome::JobOutcome {
    finished(json!({"verdict": "fail", "delegate": what}))
}

fn passes() -> carrier_dynamic::outcome::JobOutcome {
    finished(json!({"verdict": "pass", "summary": "fine"}))
}

#[tokio::test]
async fn a_users_agent_comes_before_the_shipped_one() {
    let world = shipped().await;
    world.workers.will("review", passes());
    let run = world.run(review(json!({}))).await;
    completed(&run);
    assert_eq!(world.workers.task("review", 1).step.config["agent_id"], "github-reviewer");

    store(&world, json!({"id": "strict", "roles": ["tester"]})).await;
    world.workers.will("review", passes());
    let run = world.run(review(json!({}))).await;
    completed(&run);
    assert_eq!(job_of(&run, "review").agent_id, "strict");
    assert_eq!(result(&run)["jobs"]["review"]["agent_id"], "strict");
    assert_eq!(world.model.asked(), 0);
}

#[tokio::test]
async fn whoever_started_the_work_finishes_it() {
    let world = shipped().await;
    world.workers.hold("review");
    world.workers.will("review", failed("pod crashed"));
    world.workers.will("review", passes());
    let id = world.start(review(json!({}))).await;
    world.started("review", 1).await;
    store(&world, json!({"id": "late", "roles": ["reviewer"]})).await;
    world.workers.release("review");
    let run = world.settled(&id).await;
    completed(&run);
    assert_eq!(world.workers.task("review", 2).step.config["agent_id"], "github-reviewer");
}

#[tokio::test]
async fn a_role_nobody_has_fails_the_step_and_says_so() {
    let world = shipped().await;
    let pool = json!([{"role": "translator"}]);
    let run = world.run(json!({"agent_pool": pool, "default_agent": false})).await;
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.state["error"].as_str().unwrap().contains("['translator']"), "{}", run.state["error"]);
}

#[tokio::test]
async fn a_researcher_answers_and_the_review_goes_on() {
    let world = shipped().await;
    store(&world, json!({"id": "library", "roles": ["researcher"]})).await;
    world.workers.will("review", wants("What does ticket ABC-1 ask for?"));
    world.workers.will("review-help", finished(json!({"summary": "ABC-1 wants a button"})));
    world.workers.will("review", passes());
    let run = world.run(review(json!({}))).await;
    completed(&run);
    assert_eq!(world.workers.order(), ["review", "review-help", "review"]);
    let asked = world.workers.input("review-help", 1);
    assert!(asked["task"].as_str().unwrap().contains("ABC-1"));
    let answered = world.workers.input("review", 2);
    assert_eq!(answered["upstream"]["review-help"]["output"]["summary"], "ABC-1 wants a button");
    assert!(world.workers.input("review", 1)["instructions"].as_str().unwrap().contains("`delegate`"));
    assert!(!answered["instructions"].as_str().unwrap().contains("`delegate`"));
    assert_eq!((result(&run)["approved"].clone(), world.model.asked()), (json!(true), 0));
}

#[tokio::test]
async fn without_a_researcher_the_review_goes_on_and_is_told() {
    let world = shipped().await;
    world.workers.will("review", wants("ticket ABC-1"));
    // Asking again does not help: now its verdict counts.
    world.workers.will("review", finished(json!({"verdict": "pass", "delegate": "ticket ABC-1", "summary": "ok"})));
    let run = world.run(review(json!({}))).await;
    completed(&run);
    assert_eq!(world.workers.order(), ["review", "review"]);
    assert!(world.workers.input("review", 2)["feedback"].as_str().unwrap().contains("could not check"));
    assert_eq!((result(&run)["needs_human"].clone(), world.model.asked()), (Value::Null, 0));
}

#[tokio::test]
async fn a_researcher_that_fails_does_not_stop_the_review() {
    for outcome in [failed("no access"), asks("which one?")] {
        let world = shipped().await;
        store(&world, json!({"id": "library", "roles": ["researcher"]})).await;
        world.workers.will("review", wants("ticket ABC-1"));
        (0..3).for_each(|_| world.workers.will("review-help", outcome.clone()));
        world.workers.will("review", passes());
        let run = world.run(review(json!({}))).await;
        completed(&run);
        assert!(world.workers.input("review", 2)["feedback"].as_str().unwrap().contains("looking it up failed"));
        assert_eq!(world.model.asked(), 0);
    }
}

#[tokio::test]
async fn repositories_come_from_the_event_or_the_step_fails() {
    let world = shipped().await;
    let steps = || json!([step(review(json!({"github_repositories": ["{trigger_payload.repo}"]})))]);
    world.workers.will("review", passes());
    let id = world.start_with(steps(), json!({}), json!({"repo": "acme/api"})).await;
    completed(&world.settled(&id).await);
    assert_eq!(world.workers.task("review", 1).step.config["github_repositories"], json!(["acme/api"]));
    // An empty list would mean every repository.
    for repo in ["", "acme", "acme/api/x"] {
        let id = world.start_with(steps(), json!({}), json!({"repo": repo})).await;
        let run = world.settled(&id).await;
        assert_eq!((run.status, world.workers.ran("review")), (RunStatus::Failed, 1), "{repo}");
    }
}
