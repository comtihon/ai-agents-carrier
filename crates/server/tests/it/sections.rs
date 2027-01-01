//! The settings of super admins, and what they are for.

use carrier_core::model::AgentDefinition;
use carrier_core::ports::{ChatMessage, ChatRole};
use carrier_core::{json, Value};
use carrier_usage::{Spender, SpentOn, Tokens};

use crate::access::{Guarded, ADMINS_WRITE};
use crate::chat::{Outside, Script};

#[tokio::test]
async fn only_super_admins_see_and_change_settings() {
    let guarded = Guarded::with(&ADMINS_WRITE, Vec::new()).await;
    let (admin, writer) = (guarded.token("ada", "ADMIN"), guarded.token("wri", "WRITER"));
    let path = "/api/v1/settings/agents";
    guarded.call(Some(&writer), "GET", "/api/v1/settings", json!({})).await.expect(403);
    guarded.call(Some(&writer), "GET", path, json!({})).await.expect(403);
    guarded.call(Some(&writer), "PUT", path, json!({ "value": {} })).await.expect(403);

    let all = guarded.call(Some(&admin), "GET", "/api/v1/settings", json!({})).await.expect(200);
    assert!(["agents", "library"].iter().all(|name| all["sections"][name]["version"] == 0), "{all}");
    let first = guarded.call(Some(&admin), "GET", path, json!({})).await.expect(200);
    assert_eq!(first["value"], json!({ "roles": ["coder", "reviewer", "validator", "bug-spotter", "researcher"] }));

    let save = |body: Value| guarded.call(Some(&admin), "PUT", path, body);
    let saved =
        save(json!({ "value": { "roles": ["coder", "tester"] }, "version": first["version"] })).await.expect(200);
    assert_eq!(saved["value"], json!({ "roles": ["coder", "tester"] }));
    save(json!({ "value": { "roles": [] }, "version": first["version"] })).await.expect(409);
    save(json!({ "value": { "rolls": [] } })).await.expect(422);
    save(json!({ "value": { "roles": ["Coder "] } })).await.expect(422);
    guarded.call(Some(&admin), "GET", "/api/v1/settings/nothing", json!({})).await.expect(404);
}

#[tokio::test]
async fn an_agent_gets_only_roles_of_the_list_and_one_model() {
    let guarded = Guarded::with(&ADMINS_WRITE, Vec::new()).await;
    let writer = guarded.token("wri", "WRITER");
    let agent = |roles: Value, input: Value| {
        json!({ "id": "a", "name": "A", "protocol": "acp", "acp_agent": "codex", "default_runtime": "docker",
                "acp_docker_image": "img", "roles": roles, "agent_input": input })
    };
    let both = json!({ "model": "old", "acp_config_options": { "model": "new", "fast": true }, "mine": 1 });
    let create = guarded.call(Some(&writer), "POST", "/api/v1/agents", agent(json!(["Coder"]), both)).await.expect(201);
    let input = json!({ "model": "new", "acp_config_options": { "fast": true }, "mine": 1 });
    assert_eq!((&create["agent_input"], &create["roles"]), (&input, &json!(["coder"])));
    let refused = guarded.call(Some(&writer), "PUT", "/api/v1/agents/a", agent(json!(["boss"]), json!({}))).await;
    assert!(refused.expect(422)["detail"].to_string().contains("unknown role 'boss'"));

    // Whoever leaves a key out removes it.
    let saved = guarded.call(Some(&writer), "PUT", "/api/v1/agents/a", agent(json!(["coder"]), json!({"model": "x"})));
    assert_eq!(saved.await.expect(200)["agent_input"], json!({ "model": "x" }));
    let roles = guarded.call(Some(&writer), "GET", "/api/v1/agents/roles", json!({})).await.expect(200);
    let coder = json!({ "name": "coder", "listed": true, "agents": 1 });
    assert!(roles["roles"].as_array().unwrap().contains(&coder), "{roles}");
}

#[tokio::test]
async fn an_older_database_is_brought_up_to_date_once() {
    let foundation = Guarded::foundation(&ADMINS_WRITE);
    let agents = foundation.store.repository::<AgentDefinition>();
    let old = |id: &str, input: Value| -> AgentDefinition {
        let agent = json!({ "id": id, "name": id, "protocol": "acp", "acp_agent": "codex", "roles": ["scribe"],
                            "agent_input": input });
        serde_json::from_value(agent).unwrap()
    };
    agents.insert(&old("told", json!({ "acp_config_options": { "model": "b" }, "model": "a" }))).await.unwrap();
    agents.insert(&old("ignored", json!({ "model": "a" }))).await.unwrap();
    let marks = foundation.store.key_values();
    let guarded = Guarded::on(foundation, Vec::new()).await;
    let running = guarded.api.app.start().await.unwrap();
    for _ in 0..500 {
        if marks.get("upgrades", "agent_roles").await.unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(json!(agents.get("told").await.unwrap().unwrap().agent_input), json!({ "model": "b" }));
    assert_eq!(json!(agents.get("ignored").await.unwrap().unwrap().agent_input), json!({}));
    let admin = guarded.token("ada", "ADMIN");
    let section = guarded.call(Some(&admin), "GET", "/api/v1/settings/agents", json!({})).await.expect(200);
    let expected = json!(["coder", "reviewer", "validator", "bug-spotter", "researcher", "scribe"]);
    assert_eq!(section["value"]["roles"], expected);
    running.stop().await;
}

#[tokio::test]
async fn scripts_are_found_by_words_and_by_a_model_among_those_the_caller_sees() {
    let script = Script::default();
    let guarded = Guarded::with(&ADMINS_WRITE, vec![Box::new(Outside(script.clone()))]).await;
    let (admin, ann, bob) =
        (guarded.token("ada", "ADMIN"), guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    let own = json!({ "id": "own", "name": "Own", "code": "pay_invoice()", "visibility": "private" });
    let all = json!({ "id": "all", "name": "Invoices", "code": "x = 1", "visibility": "public" });
    guarded.call(Some(&ann), "POST", "/api/v1/scripts", own).await.expect(201);
    guarded.call(Some(&ann), "POST", "/api/v1/scripts", all).await.expect(201);
    let search = "/api/v1/scripts?search=invoice&view=summary";
    let ids = |found: Value| found.as_array().unwrap().iter().map(|s| s["id"].clone()).collect::<Vec<_>>();
    let mine = guarded.call(Some(&ann), "GET", search, json!({})).await.expect(200);
    assert_eq!(mine[1]["match"], json!({ "fields": ["code"], "line": 1, "excerpt": "pay_invoice()" }));
    assert!(mine[1].get("code").is_none());
    assert_eq!(ids(mine), ["all", "own"]);
    assert_eq!(ids(guarded.call(Some(&bob), "GET", search, json!({})).await.expect(200)), ["all"]);

    let ask = json!({ "messages": [{ "role": "user", "content": "who pays?" }] });
    let path = "/api/v1/scripts/ai-search";
    let status = guarded.call(Some(&bob), "GET", path, json!({})).await.expect(200);
    assert_eq!(status["available"], json!(false));
    guarded.call(Some(&bob), "POST", path, ask.clone()).await.expect(503);
    let choose = |provider: &str| json!({ "value": { "search_llm": { "provider": provider, "model": "small" } } });
    guarded.call(Some(&admin), "PUT", "/api/v1/settings/library", choose("other")).await.expect(422);
    guarded.call(Some(&admin), "PUT", "/api/v1/settings/library", choose("m")).await.expect(200);
    let status = guarded.call(Some(&bob), "GET", path, json!({})).await.expect(200);
    assert_eq!(status, json!({ "available": true, "reason": null }));

    // Made up, or somebody else's: the caller does not hear of it.
    let answer = r#"{"answer": "This.", "scripts": [{"id": "own", "why": "pays"}, {"id": "all", "why": "maybe"}]}"#;
    script.next(vec![ChatMessage::new(ChatRole::Assistant, answer)]);
    let found = guarded.call(Some(&bob), "POST", path, ask).await.expect(200);
    assert_eq!((ids(found["scripts"].clone()), &found["scripts"][0]["why"]), (vec![json!("all")], &json!("maybe")));
    let asked = script.last();
    assert_eq!(asked.model.as_deref(), Some("small"));
    assert!(!asked.messages[0].content.contains("pay_invoice"));

    // It is counted for who asked, and is nothing of the runs.
    let spent = |user: &str| {
        let user = Spender::User(user.to_owned());
        let since = chrono::Utc::now() - chrono::TimeDelta::hours(1);
        let ledger = &guarded.api.app.services.usage;
        async move { ledger.spent(&user, SpentOn::Everything, since).await.unwrap() }
    };
    assert_eq!(spent("bob").await, Tokens { input: 10, cached_input: 3, output: 2, total: 12 });
    assert_eq!(spent("ann").await, Tokens::default());
}

#[tokio::test]
async fn runs_of_starred_workflows_come_first_on_every_page() {
    let guarded = Guarded::with(&ADMINS_WRITE, Vec::new()).await;
    let (ann, bob) = (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"));
    for id in ["a", "b"] {
        let workflow = json!({ "id": id, "name": id, "steps": [], "visibility": "public" });
        guarded.call(Some(&ann), "POST", "/api/v1/workflows", workflow).await.expect(201);
    }
    let mut started = Vec::new();
    for id in ["a", "b", "a", "b", "b"] {
        let start = json!({ "workflow_id": id, "user_request": "go" });
        let run = guarded.call(Some(&ann), "POST", "/api/v1/workflows/runs", start).await.expect(200);
        started.push(run["id"].clone());
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    guarded.call(Some(&ann), "PUT", "/api/v1/workflows/a/star", json!({})).await.expect(204);
    guarded.call(Some(&ann), "PUT", "/api/v1/workflows/gone/star", json!({})).await.expect(404);

    let page = |token: String, offset: usize, limit: usize| {
        let path = format!("/api/v1/workflows/runs?starred_first=true&offset={offset}&limit={limit}");
        let guarded = &guarded;
        async move {
            let page = guarded.call(Some(&token), "GET", &path, json!({})).await.expect(200);
            assert_eq!(page["total"], 5);
            page["runs"].as_array().unwrap().iter().map(|run| run["id"].clone()).collect::<Vec<_>>()
        }
    };
    let ordered = |order: [usize; 5]| order.map(|index| started[index].clone()).to_vec();
    let expected = ordered([2, 0, 4, 3, 1]);
    assert_eq!(page(ann.clone(), 0, 50).await, expected);
    for limit in 1..=5 {
        let mut all = Vec::new();
        for offset in (0..5).step_by(limit) {
            all.extend(page(ann.clone(), offset, limit).await);
        }
        assert_eq!(all, expected, "pages of {limit}");
    }
    assert_eq!(page(bob, 0, 50).await, ordered([4, 3, 2, 1, 0]));

    let list = guarded.call(Some(&ann), "GET", "/api/v1/workflows", json!({})).await.expect(200);
    let stars: Vec<_> = list.as_array().unwrap().iter().map(|w| (w["id"].clone(), w["starred"].clone())).collect();
    assert!(stars.contains(&(json!("a"), json!(true))) && stars.contains(&(json!("b"), json!(false))), "{stars:?}");
    guarded.call(Some(&ann), "DELETE", "/api/v1/workflows/a/star", json!({})).await.expect(204);
    assert_eq!(page(ann, 0, 50).await, ordered([4, 3, 2, 1, 0]));
}

#[tokio::test]
async fn super_admins_can_leave_out_system_items() {
    let foundation = Guarded::foundation(&ADMINS_WRITE);
    let workflows = foundation.store.repository::<carrier_core::model::WorkflowDefinition>();
    for (id, integration) in [("mine", Value::Null), ("theirs", json!("github"))] {
        let workflow = json!({ "id": id, "name": id, "integration": integration, "visibility": "public" });
        workflows.insert(&serde_json::from_value(workflow).unwrap()).await.unwrap();
    }
    let run = |id: &str, workflow: &str| -> carrier_core::model::Run {
        serde_json::from_value(json!({ "id": id, "graph_id": workflow, "status": "completed" })).unwrap()
    };
    foundation.store.runs().create(&run("r1", "mine")).await.unwrap();
    foundation.store.runs().create(&run("r2", "theirs")).await.unwrap();
    let guarded = Guarded::on(foundation, Vec::new()).await;
    let (admin, writer) = (guarded.token("ada", "ADMIN"), guarded.token("wri", "WRITER"));
    let ids = |token: String, path: &'static str| {
        let guarded = &guarded;
        async move {
            let found = guarded.call(Some(&token), "GET", path, json!({})).await.expect(200);
            let rows = found.get("runs").unwrap_or(&found).as_array().unwrap().clone();
            let mut ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect();
            ids.sort();
            ids
        }
    };
    assert_eq!(ids(admin.clone(), "/api/v1/workflows?include_system=false").await, ["mine"]);
    assert_eq!(ids(admin.clone(), "/api/v1/workflows").await, ["mine", "theirs"]);
    assert_eq!(ids(admin.clone(), "/api/v1/workflows/runs?include_system=false").await, ["r1"]);
    assert_eq!(ids(admin.clone(), "/api/v1/workflows/runs").await, ["r1", "r2"]);
    assert_eq!(ids(writer.clone(), "/api/v1/workflows?include_system=true").await, ["mine"]);
    assert_eq!(ids(writer.clone(), "/api/v1/workflows/runs?include_system=true").await, ["r1"]);
    // Shipped agents stay usable for everybody; only super admins hide them.
    let all = ids(admin.clone(), "/api/v1/agents").await;
    assert_eq!(ids(writer, "/api/v1/agents?include_system=false").await, all);
    assert!(ids(admin, "/api/v1/agents?include_system=false").await.len() < all.len() || all.is_empty());
}
