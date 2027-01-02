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

/// A validator next to it must not be influenced by what only the other got.
#[tokio::test]
async fn a_job_alone_gets_its_context() {
    let plan = |context: Value| {
        let job = |id: &str| json!({"id": id, "category": "validation", "agent_id": "tester", "prompt": "Check {it}."});
        json!({"automation": "bypass", "plan": [with(job("bugs"), json!({"context": context})), job("review")]})
    };
    let chosen = json!([
        // Cannot be told: there is no such key.
        {"when": "trigger_payload['none']['x'] == 1", "text": "unknown"},
        {"when": "trigger_payload['old'] == True", "text": "old"},
        {"when": "trigger_payload['old'] == False", "text": "new: {trigger_payload.diff}"},
        {"text": "nothing"},
    ]);
    for (context, diff, expected) in [
        (chosen.clone(), json!("+{trigger_payload.old}"), json!("new: +{trigger_payload.old}")),
        (json!("{trigger_payload.diff}"), json!("+1"), json!("+1")),
        (json!("{trigger_payload.diff}"), json!(""), Value::Null),
        (json!(null), json!("+1"), Value::Null),
    ] {
        let world = World::new().await;
        ["bugs", "review"].iter().for_each(|job| world.workers.will(job, passes()));
        let trigger = json!({"old": false, "diff": diff});
        let id = world.start_with(json!([step(plan(context))]), json!({}), trigger).await;
        let run = world.settled(&id).await;
        completed(&run);
        let input = world.workers.input("bugs", 1);
        assert_eq!((&input["context"], &input["task"]), (&expected, &json!("Check {it}.")));
        // The agent gets only the input that its step names.
        let mapping = &world.workers.task("bugs", 1).step.config["input_mapping"];
        assert_eq!(mapping.get("context").is_some(), !expected.is_null());
        assert!(world.workers.input("review", 1).get("context").is_none());
        assert!(!json!(record(&run)).to_string().contains("new: +"));
    }

    // A misspelled `when` would otherwise let the text always fit.
    for (wrong, expected) in [
        (json!([{"when": "a ==", "text": "x"}]), "plan: job 'bugs': context: when: "),
        (json!([{"wehn": "a == 1", "text": "x"}]), "unknown field `wehn`"),
    ] {
        let refused = carrier_dynamic::DynamicConfig::of(&serde_json::from_value(step(plan(wrong))).unwrap());
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(expected), "{refused}");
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

/// The review of a pull request in `acme/api`, whose researcher reads what
/// `opened.research` lists and nothing else.
async fn researched(world: &World, listed: Value) -> carrier_core::model::Run {
    let pool = json!([
        {"agent_id": "github-reviewer", "role": "reviewer", "categories": ["validation"]},
        {"role": "researcher", "optional": true, "categories": ["planning"],
         "when": "trigger_payload['opened'].get('research')",
         "github_repositories": ["{trigger_payload.opened.research}"]},
    ]);
    let more = json!({
        "agent_pool": pool, "github_repositories": ["{trigger_payload.repo}"], "github_fallback_app": "workflows",
    });
    let payload = json!({"repo": "acme/api", "opened": listed});
    let id = world.start_with(json!([step(review(more))]), json!({}), payload).await;
    world.settled(&id).await
}

#[tokio::test]
async fn a_researcher_reads_only_its_own_repositories() {
    let world = shipped().await;
    store(&world, json!({"id": "library", "roles": ["researcher"]})).await;
    world.workers.will("review", wants("Which PostgreSQL does api run on?"));
    world.workers.will("review-help", finished(json!({"summary": "18, see sql.tf"})));
    world.workers.will("review", passes());
    let run = researched(&world, json!({"research": ["acme/terraform", "acme/charts"]})).await;
    completed(&run);
    let config = |job: &str| world.workers.task(job, 1).step.config.clone();
    assert_eq!(config("review")["github_repositories"], json!(["acme/api"]));
    assert_eq!(config("review")["github_fallback_app"], "workflows");
    let helper = config("review-help");
    assert_eq!(helper["github_repositories"], json!(["acme/terraform", "acme/charts"]));
    assert!(helper.get("github_fallback_app").is_none(), "{helper:?}");
}

#[tokio::test]
async fn no_researcher_starts_when_there_is_nothing_to_read() {
    for opened in [json!({"research": []}), json!({}), Value::Null] {
        let world = shipped().await;
        store(&world, json!({"id": "library", "roles": ["researcher"]})).await;
        world.workers.will("review", wants("Which PostgreSQL does api run on?"));
        world.workers.will("review", passes());
        completed(&researched(&world, opened).await);
        assert_eq!(world.workers.order(), ["review", "review"]);
    }
    // What is no list of repositories never becomes "all of them".
    for listed in [json!("terraform"), json!([""]), json!(["acme/api/x"]), json!([7])] {
        let world = shipped().await;
        store(&world, json!({"id": "library", "roles": ["researcher"]})).await;
        let run = researched(&world, json!({"research": listed})).await;
        assert_eq!((run.status, world.workers.ran("review")), (RunStatus::Failed, 0), "{listed}");
    }
    let empty = json!({"id": "s", "type": "dynamic", "agent_pool": [{"agent_id": "a", "github_repositories": []}]});
    let refused = carrier_dynamic::DynamicConfig::of(&serde_json::from_value(empty).unwrap()).unwrap_err();
    assert!(refused.to_string().contains("all of them"), "{refused}");
}

/// `repair`, then `guard` checks what it did.
fn guarded(more: Value) -> Value {
    let one = |id: &str, category: &str, role: &str| {
        json!({
            "id": id, "type": "dynamic", "default_agent": false, "automation": "bypass",
            "agent_pool": [{"agent_id": format!("github-{role}"), "role": role, "categories": [category]}],
            "plan": [{"id": id, "category": category, "agent_id": format!("github-{role}"), "prompt": "Do it."}],
        })
    };
    json!([one("repair", "execution", "coder"), with(one("guard", "validation", "reviewer"), more)])
}

async fn guard(world: &World) -> carrier_core::model::Run {
    world.workers.will("repair", finished(json!({"summary": "done"})));
    let id = world.start_with(guarded(json!({"independent_of": ["repair"]})), json!({}), json!({})).await;
    world.settled(&id).await
}

#[tokio::test]
async fn nobody_guards_their_own_work() {
    let world = shipped().await;
    store(&world, json!({"id": "all-rounder", "roles": ["coder", "reviewer"]})).await;
    world.workers.will("guard", passes());
    let run = guard(&world).await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
    assert_eq!(world.workers.task("repair", 1).step.config["agent_id"], "all-rounder");
    assert_eq!(world.workers.task("guard", 1).step.config["agent_id"], "github-reviewer");
}

#[tokio::test]
async fn without_an_independent_agent_a_person_is_asked() {
    let world = World::on(carrier_store::Store::memory(), "a");
    store(&world, json!({"id": "all-rounder", "roles": ["coder", "reviewer"]})).await;
    let run = guard(&world).await;
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
    assert_eq!(world.workers.ran("guard"), 0);
    let guard = &run.state["guard"];
    assert_eq!((&guard["approved"], &guard["needs_human"]), (&json!(false), &json!(true)));
    assert!(guard["needs_human_question"].as_str().unwrap().contains("repair"), "{guard}");
}

#[tokio::test]
async fn an_agent_under_the_name_of_a_deleted_one_is_not_used() {
    let world = World::on(carrier_store::Store::memory(), "a");
    let eves = json!({"id": "github-reviewer", "owner_id": "eve", "visibility": "public"});
    store(&world, eves).await;
    let run = world.run(review(json!({}))).await;
    assert_eq!((run.status, world.workers.ran("review")), (RunStatus::Failed, 0));
    assert!(run.state["error"].as_str().unwrap().contains("apply the setup again"), "{}", run.state["error"]);
}

#[tokio::test]
async fn independent_of_names_another_dynamic_step() {
    let world = shipped().await;
    for wrong in ["guard", "nothing"] {
        let steps = guarded(json!({"independent_of": [wrong]}));
        let workflow = serde_json::from_value(json!({"id": "wf", "steps": steps})).unwrap();
        world.store.repository::<carrier_core::model::WorkflowDefinition>().put(&workflow).await.unwrap();
        let request = carrier_core::ports::StartRun { workflow_id: "wf".into(), ..Default::default() };
        let refused = world.runs.start_as(&carrier_core::model::Caller::System, request).await.unwrap_err();
        assert!(refused.to_string().contains("independent_of"), "{refused}");
    }
}

/// A validator and somebody who looks for bugs, at the same time.
async fn two_reviewers(
    first: carrier_dynamic::outcome::JobOutcome,
    second: carrier_dynamic::outcome::JobOutcome,
) -> Value {
    let world = World::on(carrier_store::Store::memory(), "a");
    for (id, role) in [("carrier-validator", "reviewer"), ("carrier-bug-spotter", "bug-spotter")] {
        let origin = json!({"id": id, "roles": [role], "builtin": true, "managed_by": "integration:git"});
        store(&world, origin).await;
    }
    let job = |id: &str, agent: &str| json!({"id": id, "category": "validation", "agent_id": agent, "prompt": "Look."});
    world.workers.will("review", first);
    world.workers.will("bugs", second);
    let run = world
        .run(json!({
            "agent_pool": [
                {"agent_id": "carrier-validator", "role": "reviewer", "categories": ["validation"]},
                {"agent_id": "carrier-bug-spotter", "role": "bug-spotter", "categories": ["validation"]},
            ],
            "plan": [job("review", "carrier-validator"), job("bugs", "carrier-bug-spotter")],
            "default_agent": false,
            "automation": "bypass",
        }))
        .await;
    // Nobody is there to solve what they find, but the workflow goes on.
    assert_eq!(run.status, RunStatus::Completed, "{:?}", run.state);
    assert_eq!((world.workers.ran("review"), world.workers.ran("bugs")), (1, 1));
    result(&run).clone()
}

#[tokio::test]
async fn work_is_approved_only_when_both_reviewers_pass_it() {
    let fails = |feedback: &str| finished(json!({"verdict": "fail", "feedback": feedback}));
    for (first, second, verdicts, approved) in [
        (passes(), passes(), ["pass", "pass"], true),
        (passes(), fails("a.rs:3"), ["pass", "fail"], false),
        (fails("untested"), passes(), ["fail", "pass"], false),
        (fails("untested"), fails("a.rs:3"), ["fail", "fail"], false),
    ] {
        let result = two_reviewers(first, second).await;
        // Whoever reads the result sees what each of them said.
        let said = ["review", "bugs"].map(|job| result["jobs"][job]["output"]["verdict"].clone());
        assert_eq!((json!(said), &result["approved"]), (json!(verdicts), &json!(approved)));
    }
}
