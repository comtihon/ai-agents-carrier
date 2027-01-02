//! Work that somebody has done in the chat of another person.

use std::time::Duration;

use carrier_core::{json, Value};

use crate::chat::{calls, text};
use crate::chat_shared::{says, shared};
use crate::chat_work::{begun, finish, one_job, run_of, start, works, world};
use crate::chat_world::until;

#[tokio::test]
async fn work_stays_with_who_asked_for_it() {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job(), finish()]);
    let (process, _) = begun(&world).await;
    let session = shared(&process).await;
    world.script.next(vec![calls("", &[start(json!({}))]), text("It began.")]);
    process.send("bob", &session, "m1", "Add a login page").await;
    says(&process, &session, "agent It began.").await;
    until("the job", async || process.get("ann", &session).await["plan"]["items"][1]["status"] == "in_progress").await;
    let path = run_of(&process, &session).await;
    let run_id = path.rsplit('/').next().unwrap().to_owned();
    let stored = world.store.runs().get(&run_id).await.unwrap().unwrap();
    assert_eq!(stored.started_by.as_deref(), Some("bob"));
    let step = stored.workflow_definition.unwrap()["steps"][0].clone();
    let pool: Vec<&Value> = step["agent_pool"].as_array().unwrap().iter().map(|agent| &agent["agent_id"]).collect();
    assert!(pool.contains(&&json!("secret-agent")), "{pool:?}: the agents of bob");
    process.call("ann", "GET", &path, Value::Null, 404).await;

    // The assistant can do no more for ann than she can.
    let tries = [
        ("stop_work", json!({ "run_id": run_id })),
        ("answer_work", json!({ "run_id": run_id, "answer": "x" })),
        start(json!({ "after": run_id })),
    ];
    world.script.next(vec![calls("", &tries), text("Not yours.")]);
    process.send("ann", &session, "m2", "Stop it").await;
    says(&process, &session, "agent Not yours.").await;
    let results = world.script.results();
    assert!(results.iter().all(|result| result.contains("belongs to another person")), "{results:?}");
    assert!(world.script.last().messages[0].content.contains("of another person here"));
    assert_eq!(works(&process, &session).await[0]["status"], "running");

    // What came of it is told for bob, whose cap it is.
    process.set(json!({ "users": [{ "user_id": "ann", "caps": { "tokens": 1 } }] })).await;
    world.script.next(vec![calls("", &[("get_run", json!({ "run_id": run_id }))]), text("The page is there.")]);
    crew.holds(false);
    says(&process, &session, "agent The page is there.").await;
    let results = world.script.results();
    assert!(!results[0].contains("not found") && results[0].contains("completed"), "{results:?}");
    process.stop().await;
}

#[tokio::test]
async fn only_who_may_decide_about_the_work_answers_it() {
    let (world, crew) = world();
    crew.plans([one_job(), finish()]);
    let (process, _) = begun(&world).await;
    process.set(json!({ "work": { "approve_plan": true } })).await;
    let session = shared(&process).await;
    world.script.next(vec![calls("", &[start(json!({}))]), text("It began.")]);
    process.send("bob", &session, "m1", "Add a login page").await;
    process.reaches("bob", &session, "needs_you").await;
    let entry = process.get("bob", &session).await["session"]["open_entries"][0].clone();
    let answer = |op: &str| json!({ "op_id": op, "entry": entry, "answer": "approve" });
    let refused = process.call("ann", "POST", &format!("{session}/answers"), answer("a1"), 403).await;
    assert!(refused["detail"].as_str().unwrap().contains("belongs to somebody else"), "{refused}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(works(&process, &session).await[0]["status"], "waiting_approval");

    world.script.next(vec![text("All done.")]);
    let given = process.call("bob", "POST", &format!("{session}/answers"), answer("a2"), 200).await;
    assert_eq!(given["answered_by"], json!({ "id": "bob", "name": "bob" }));
    let late = process.call("ann", "POST", &format!("{session}/answers"), answer("a3"), 409).await;
    assert_eq!(late["detail"], "bob has already answered");
    says(&process, &session, "agent All done.").await;
    let run = process.get("bob", &run_of(&process, &session).await).await;
    assert_eq!(run["status"], "completed");
    process.stop().await;
}
