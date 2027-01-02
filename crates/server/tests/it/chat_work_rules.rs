//! Who sees the work somebody starts in the chat, and what caps do to it.

use carrier_core::model::{Visibility, WorkflowDefinition};
use carrier_core::{json, Value};

use crate::chat::{calls, text};
use crate::chat_work::{begun, finish, one_job, run_of, says_last, start, works, world};
use crate::chat_world::{until, Process, World, SESSIONS};

/// The workflow that has the work of ann.
async fn place_of_ann() -> String {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job()]);
    let (process, session) = begun(&world).await;
    begins(&world, &process, "ann", &session).await;
    let run = process.get("ann", &run_of(&process, &session).await).await;
    process.stop().await;
    run["workflow_id"].as_str().unwrap().to_owned()
}

async fn begins(world: &World, process: &Process, who: &str, session: &str) {
    world.script.next(vec![calls("", &[start(json!({}))]), text("It began.")]);
    process.send(who, session, "m1", "Add a login page").await;
    let began = async || process.told(who, session).await.contains(&"agent It began.".into());
    until("the work", began).await;
}

/// The id says whose work it is, and can be worked out by anybody.
#[tokio::test]
async fn whoever_took_the_id_before_sees_nothing_of_the_work() {
    let id = place_of_ann().await;
    let grants = json!([{ "id": "g", "grantee_type": "user", "grantee_id": "ann", "access": "read_write" }]);
    let cron = json!([{ "id": "tick", "type": "cron", "schedule": "* * * * *" }]);
    for extra in [
        json!({ "visibility": "private" }),
        json!({ "visibility": "private", "grants": grants, "approvers": ["bob"] }),
        json!({ "visibility": "public", "steps": cron }),
        json!({ "visibility": "private", "owner_id": "ann", "grants": [
            { "id": "g", "grantee_type": "user", "grantee_id": "bob", "access": "read_write" },
        ] }),
    ] {
        let (world, crew) = world();
        crew.plans([one_job(), finish()]);
        let mut taken = json!({ "id": id, "name": "Mine", "owner_id": "bob", "steps": [] });
        taken.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let taken: WorkflowDefinition = serde_json::from_value(taken).unwrap();
        world.store.repository().insert(&taken).await.unwrap();

        let (process, session) = begun(&world).await;
        world.script.next(vec![calls("", &[start(json!({}))]), text("It began."), text("All done.")]);
        process.send("ann", &session, "m1", "Add a login page").await;
        says_last(&process, &session, "agent All done.").await;
        let run = run_of(&process, &session).await;
        assert_eq!(process.get("ann", &run).await["workflow_id"], json!(id), "{extra}");
        process.call("bob", "GET", &run, Value::Null, 404).await;
        process.call("bob", "POST", &format!("{run}/approve"), json!({}), 404).await;
        process.call("bob", "GET", &format!("/api/v1/workflows/{id}"), Value::Null, 404).await;
        assert_eq!(process.get("bob", "/api/v1/workflows/runs").await["total"], json!(0), "{extra}");
        let stored = world.store.repository::<WorkflowDefinition>().get(&id).await.unwrap().unwrap();
        assert_eq!(
            (stored.ownership.owner_id.as_deref(), stored.ownership.visibility, stored.ownership.grants.len()),
            (Some("ann"), Visibility::Private, 0),
            "{extra}"
        );
        assert!(stored.approvers.is_empty() && stored.steps.iter().all(|step| step.kind == "dynamic"));
        process.stop().await;
    }
}

#[tokio::test]
async fn nobody_makes_shares_or_changes_the_workflow_of_the_work() {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job()]);
    let (process, session) = begun(&world).await;
    let workflow = |id: &str| json!({ "id": id, "name": "Mine", "steps": [] });
    for who in ["bob", "ada"] {
        let refused = process.call(who, "POST", "/api/v1/workflows", workflow("chat-work-1"), 422).await;
        assert!(refused.to_string().contains("reserved"), "{refused}");
        let draft = json!({ "definition": { "name": "Mine", "steps": [] } });
        process.call(who, "PUT", "/api/v1/drafts/workflows/chat-work-1", draft, 200).await;
        process.call(who, "POST", "/api/v1/drafts/workflows/chat-work-1/publish", json!({}), 422).await;
    }

    begins(&world, &process, "ann", &session).await;
    let run = process.get("ann", &run_of(&process, &session).await).await;
    let id = run["workflow_id"].as_str().unwrap();
    let path = format!("/api/v1/workflows/{id}");
    let grant = json!({ "grantee_type": "user", "grantee_id": "bob" });
    process.call("bob", "POST", "/api/v1/workflows", workflow(id), 409).await;
    for who in ["ann", "ada"] {
        let public = json!({ "name": "Mine", "steps": [], "visibility": "public" });
        process.call(who, "PUT", &path, public, 403).await;
        process.call(who, "POST", &format!("{path}/grants"), grant.clone(), 422).await;
        process.call(who, "POST", &format!("{path}/duplicate"), json!({}), 422).await;
        process.call(who, "DELETE", &path, Value::Null, 403).await;
    }
    // Nor does it tell what the work is.
    let shown = process.get("ann", &path).await;
    assert!(!shown.to_string().contains("Login page"), "{shown}");
    assert_eq!((&shown["managed_by"], &shown["readonly"]), (&json!("chat"), &json!(true)));
    assert_eq!(run["workflow_managed_by"], "chat");
    process.stop().await;
}

/// A super admin also sees the private agents of others, but cannot use them.
#[tokio::test]
async fn the_work_of_a_super_admin_gets_the_agents_they_may_use() {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job()]);
    let (process, _) = begun(&world).await;
    let session = process.session("ada").await;
    begins(&world, &process, "ada", &session).await;
    let work = process.get("ada", &session).await["session"]["work"].clone();
    let run = world.store.runs().get(work[0]["run_id"].as_str().unwrap()).await.unwrap().unwrap();
    let pool = run.workflow_definition.unwrap()["steps"][0]["agent_pool"].to_string();
    assert!(pool.contains("\"coder\"") && !pool.contains("secret-agent"), "{pool}");
    process.stop().await;
}

#[tokio::test]
async fn two_chats_of_one_user_start_work_at_the_same_moment() {
    let (world, crew) = world();
    crew.holds(true);
    crew.plans([one_job(), one_job()]);
    let (process, first) = begun(&world).await;
    let made = process.call("ann", "POST", SESSIONS, json!({ "op_id": "other" }), 201).await;
    let second = format!("{SESSIONS}/{}", made["session"]["id"].as_str().unwrap());
    let begin = calls("", &[start(json!({}))]);
    // Whichever asks first: two starts, then two answers.
    world.script.next(vec![begin.clone(), begin, text("It began."), text("It began.")]);
    tokio::join!(
        process.send("ann", &first, "m1", "Add a login page"),
        process.send("ann", &second, "m1", "Add a logout page")
    );
    until("both answers", async || world.script.asked() == 4).await;
    let (one, two) = (works(&process, &first).await, works(&process, &second).await);
    assert_eq!(one.as_array().unwrap().len() + two.as_array().unwrap().len(), 2);
    for session in [&first, &second] {
        let told = process.told("ann", session).await;
        assert!(!told.contains(&"tool start_work failed".into()), "{told:?}");
    }
    process.stop().await;
}

#[tokio::test]
async fn a_cap_of_messages_holds_back_no_result_but_a_budget_does() {
    let message = json!({ "messages": 1 });
    for (caps, is_told) in [(message, true), (json!({ "messages": 1, "tokens": 1 }), false)] {
        let (world, crew) = world();
        crew.holds(true);
        crew.plans([one_job(), finish()]);
        let (process, session) = begun(&world).await;
        begins(&world, &process, "ann", &session).await;
        process.reaches("ann", &session, "idle").await;
        process.set(json!({ "users": [{ "user_id": "ann", "caps": caps }] })).await;
        let more = json!({ "op_id": "m2", "text": "more" });
        process.call("ann", "POST", &format!("{session}/messages"), more, 409).await;
        world.script.next(vec![text("All done.")]);
        crew.holds(false);
        if is_told {
            says_last(&process, &session, "agent All done.").await;
        } else {
            process.reaches("ann", &session, "out_of_quota").await;
            let last = process.told("ann", &session).await.pop().unwrap();
            assert!(last.contains("What came of the work waits"), "{last}");
            process.set(json!({ "users": [] })).await;
            process.send("ann", &session, "m3", "And?").await;
            let is_told = async || process.told("ann", &session).await.contains(&"agent All done.".into());
            until("the result", is_told).await;
        }
        process.stop().await;
    }
}
