//! `/concurrency/limits`: limits of workflows, agents and machines.

use std::sync::Arc;
use std::time::Duration;

use carrier_agents::model::Runner;
use carrier_core::model::{AgentDefinition, WorkflowDefinition};
use carrier_core::ports::Repository;
use carrier_core::{json, Value};
use carrier_server::app::{App, Foundation};
use carrier_server::plugins;
use chrono::Utc;
use serde::de::DeserializeOwned;

use crate::access::Guarded;
use crate::support::Api;

const LIMITS: &str = "/api/v1/concurrency/limits";

fn parsed<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// Two people's items, some shared and some not.
async fn stock(foundation: &Foundation) {
    let workflows: Arc<dyn Repository<WorkflowDefinition>> = Arc::clone(&foundation.workflows);
    for workflow in [
        json!({"id": "open", "name": "Open", "max_concurrency": 2, "visibility": "public", "owner_id": "ada"}),
        json!({"id": "secret", "name": "Secret", "max_concurrency": 1, "visibility": "private", "owner_id": "ada"}),
        json!({"id": "fixed", "name": "Fixed", "max_concurrency": 1, "visibility": "public", "readonly": true}),
        json!({"id": "bobs", "name": "Bobs", "visibility": "private", "owner_id": "bob"}),
    ] {
        workflows.put(&parsed(workflow)).await.unwrap();
    }
    let agents = foundation.store.repository::<AgentDefinition>();
    for agent in [
        json!({"id": "coder", "name": "Coder", "max_concurrency": 3, "visibility": "private", "owner_id": "bob"}),
        json!({"id": "hidden", "name": "Hidden", "max_concurrency": 1, "visibility": "private", "owner_id": "ada",
               "default_runtime": "runner", "runner_id": "box", "acp_agent": "codex"}),
    ] {
        agents.put(&parsed(agent)).await.unwrap();
    }
    let runners = foundation.store.repository::<Runner>();
    let source = json!({"repo_id": "r", "repo_name": "infra", "path": "", "commit": "", "mode": "", "blob": ""});
    for runner in [
        json!({"id": "box", "name": "Box", "visibility": "public", "owner_id": "bob"}),
        json!({"id": "git", "name": "Git", "visibility": "public", "owner_id": "bob", "source": source,
               "agent_concurrency": {"claude": 1}}),
    ] {
        runners.put(&parsed(runner)).await.unwrap();
    }
}

fn keys(limits: &Value, kind: &str) -> Vec<String> {
    limits[kind].as_array().unwrap().iter().map(|limit| limit["key"].as_str().unwrap().to_owned()).collect()
}

async fn people() -> Guarded {
    let foundation = Guarded::foundation(&[]);
    stock(&foundation).await;
    Guarded::on(foundation, plugins::all()).await
}

#[tokio::test]
async fn everybody_sees_the_limits_of_what_they_may_see() {
    let guarded = people().await;
    // Before anything runs, the machine gets the limit that counted for it.
    let running = guarded.api.app.start().await.unwrap();
    let leases = guarded.api.app.services.store.leases();
    let ttl = Duration::from_secs(60);
    for (holder, workflow) in [("run-1", "open"), ("run-2", "secret")] {
        leases.acquire("runner:box:codex", holder, 1, ttl, Utc::now()).await.unwrap();
        let details = json!({"run_id": holder, "workflow_id": workflow, "step_id": "s", "agent_id": "a"});
        leases.annotate("runner:box:codex", holder, details.as_object().unwrap().clone()).await.unwrap();
    }
    let (ada, bob) = (guarded.token("ada", "WRITER"), guarded.token("bob", "WRITER"));
    let reader = guarded.token("rea", "READER");
    let seen = async |token: &str, query: &str| {
        guarded.call(Some(token), "GET", &format!("{LIMITS}{query}"), json!({})).await.expect(200)
    };

    let limits = seen(&bob, "").await;
    assert_eq!(keys(&limits, "workflows"), ["workflow:fixed", "workflow:open"]);
    assert_eq!(keys(&limits, "agents"), ["agent:coder"]);
    assert_eq!(keys(&limits, "runtimes"), ["runner:box:codex", "runner:git:claude"]);
    let on_box = &limits["runtimes"][0];
    let identity = |row: &Value| json!([row["kind"], row["name"], row["runner_id"], row["acp_agent"], row["limit"]]);
    assert_eq!(identity(on_box), json!(["runtime", "Box", "box", "codex", 1]));
    let source = &on_box["source"];
    assert_eq!((&source["type"], &source["field"]), (&json!("runner"), &json!("agent_concurrency.codex")));
    assert_eq!((&source["copied_from"]["agents"], &source["copied_from"]["hidden"]), (&json!([]), &json!(1)));
    assert_eq!((&on_box["used"], &on_box["can_edit"]), (&json!(1), &json!(true)));
    let holder = &on_box["holders"][0];
    let named = json!([holder["run_id"], holder["step_id"], holder["workflow_name"], holder["hidden"]]);
    assert_eq!(named, json!(["run-1", "s", "Open", false]));
    let waiter = &on_box["queue"][0];
    for name in ["id", "run_id", "step_id", "agent_id", "workflow_id", "workflow_name"] {
        assert_eq!(waiter[name], Value::Null, "{name}");
    }
    assert_eq!((&waiter["hidden"], &waiter["position"]), (&json!(true), &json!(1)));
    assert!(waiter["enqueued_at"].is_string());
    let from_git = &limits["runtimes"][1];
    assert_eq!((&from_git["source"]["repo"], &from_git["can_edit"]), (&json!("infra"), &json!(false)));
    let editable = |limits: &Value| limits["workflows"].as_array().unwrap().iter().all(|w| w["can_edit"] == true);
    assert!(!editable(&limits));

    let limits = seen(&ada, "").await;
    assert_eq!(keys(&limits, "workflows"), ["workflow:fixed", "workflow:open", "workflow:secret"]);
    assert_eq!(limits["runtimes"][0]["queue"][0]["workflow_name"], "Secret");
    assert_eq!(limits["runtimes"][0]["source"]["copied_from"]["agents"], json!([{"id": "hidden", "name": "Hidden"}]));
    assert_eq!(
        (&limits["workflows"][0]["can_edit"], &limits["workflows"][1]["can_edit"]),
        (&json!(false), &json!(true))
    );

    let limits = seen(&reader, "?kind=runtime").await;
    assert_eq!((keys(&limits, "workflows").len(), keys(&limits, "runtimes").len()), (0, 2));
    assert_eq!(limits["runtimes"][0]["can_edit"], false);
    assert_eq!(keys(&seen(&bob, "?key=agent:coder").await, "agents"), ["agent:coder"]);
    guarded.call(Some(&bob), "GET", &format!("{LIMITS}?kind=x"), json!({})).await.expect(422);

    // The older view knows no workflows and gives no names away.
    let rows = guarded.call(Some(&bob), "GET", "/api/v1/agent-runtimes/concurrency", json!({})).await.expect(200);
    let known: Vec<_> = rows.as_array().unwrap().iter().map(|row| row["key"].as_str().unwrap()).collect();
    assert_eq!(known, ["agent:coder", "runner:box:codex", "runner:git:claude"]);
    assert!(!rows.to_string().contains("workflow_name") && !rows.to_string().contains("run-2"), "{rows}");
    running.stop().await;
}

#[tokio::test]
async fn a_limit_is_changed_by_whoever_may_edit_the_item() {
    let guarded = people().await;
    let (ada, bob) = (guarded.token("ada", "WRITER"), guarded.token("bob", "WRITER"));
    let reader = guarded.token("rea", "READER");
    let bobs = json!({"kind": "workflow", "workflow_id": "bobs", "limit": 2});
    let call = async |token: &str, method: &str, key: &str, body: Value, status: u16| {
        guarded.call(Some(token), method, &format!("{LIMITS}{key}"), body).await.expect(status)
    };

    call(&reader, "POST", "", bobs.clone(), 403).await;
    call(&ada, "POST", "", bobs.clone(), 404).await;
    let made = call(&bob, "POST", "", bobs.clone(), 201).await;
    assert_eq!((&made["key"], &made["limit"], &made["used"]), (&json!("workflow:bobs"), &json!(2), &json!(0)));
    call(&bob, "POST", "", bobs, 409).await;
    let changed = call(&bob, "PUT", "/workflow%3Abobs", json!({"limit": 5}), 200).await;
    assert_eq!(changed["limit"], 5);
    call(&bob, "PUT", "/workflow:bobs", json!({"limit": 0}), 422).await;
    call(&ada, "PUT", "/workflow:bobs", json!({"limit": 1}), 404).await;
    call(&ada, "DELETE", "/workflow:bobs", json!({}), 404).await;
    let stored = guarded.call(Some(&bob), "GET", "/api/v1/workflows/bobs", json!({})).await.expect(200);
    assert_eq!(stored["max_concurrency"], 5);
    call(&bob, "DELETE", "/workflow:bobs", json!({}), 204).await;
    call(&bob, "DELETE", "/workflow:bobs", json!({}), 404).await;

    // Seen, but not theirs or nobody's to change.
    call(&bob, "PUT", "/workflow:open", json!({"limit": 1}), 403).await;
    call(&bob, "DELETE", "/workflow:fixed", json!({}), 403).await;
    // The value it has already is no way around that.
    for limit in [1, 2] {
        call(&bob, "PUT", "/runner:git:claude", json!({"limit": limit}), 403).await;
    }
    call(&bob, "DELETE", "/runner:git:claude", json!({}), 403).await;
    let builtin = json!({"kind": "agent", "agent_id": "carrier-default", "limit": 1});
    let refused = guarded.call(Some(&bob), "POST", LIMITS, builtin).await.status.as_u16();
    assert!([403, 404].contains(&refused), "{refused}");

    let runtime = |limit: u32| json!({"kind": "runtime", "runner_id": "box", "acp_agent": "claude", "limit": limit});
    call(&ada, "POST", "", runtime(1), 403).await;
    call(&bob, "POST", "", runtime(1), 201).await;
    call(&bob, "PUT", "/runner:box:claude", json!({"limit": 4}), 200).await;
    call(&bob, "DELETE", "/runner:box:claude", json!({}), 204).await;
    call(&bob, "PUT", "/agent:coder", json!({"limit": 1}), 200).await;
    call(&bob, "DELETE", "/agent:coder", json!({}), 204).await;
    call(&bob, "POST", "", json!({"kind": "agent", "agent_id": "coder", "limit": 1}), 201).await;
    for wrong in [json!({"kind": "team", "limit": 1}), json!({"kind": "agent", "limit": 1}), json!({"limit": 1})] {
        call(&bob, "POST", "", wrong, 422).await;
    }
    call(&bob, "DELETE", "/nonsense", json!({}), 404).await;
}

#[tokio::test]
async fn saving_a_workflow_keeps_a_limit_it_does_not_name() {
    let api = Api::from(Foundation::memory(&[]).unwrap(), plugins::all()).await;
    let made = api.post("/api/v1/workflows", json!({"id": "w", "name": "W", "max_concurrency": 2})).await.expect(201);
    assert_eq!(made["max_concurrency"], 2);
    let save = async |body: Value, status| api.call("PUT", "/api/v1/workflows/w", Some(&body)).await.expect(status);
    assert_eq!(save(json!({"name": "New"}), 200).await["max_concurrency"], 2);
    save(json!({"name": "New", "max_concurrency": 0}), 422).await;
    assert_eq!(save(json!({"name": "New", "max_concurrency": null}), 200).await.get("max_concurrency"), None);
}

#[tokio::test]
async fn a_limit_of_a_machine_survives_the_next_starts() {
    let store = carrier_store::Store::memory();
    let start = async || {
        let mut foundation = Foundation::memory(&[]).unwrap();
        foundation.store = store.clone();
        let app = App::build(foundation, plugins::all()).await.unwrap();
        app.start().await.unwrap().stop().await;
    };
    let mut foundation = Foundation::memory(&[]).unwrap();
    foundation.store = store.clone();
    stock(&foundation).await;
    start().await;
    let runners = store.repository::<Runner>();
    let mut runner: Runner = runners.get("box").await.unwrap().unwrap();
    assert_eq!(json!(runner.agent_concurrency), json!({"codex": 1}));
    runner.agent_concurrency.clear();
    runners.put(&runner).await.unwrap();
    start().await;
    assert!(runners.get("box").await.unwrap().unwrap().agent_concurrency.is_empty());
}
