//! `/mcp/management`: what it offers, whose permissions count, and what the
//! tools answer.

use axum::body::Body;
use axum::http::Request;
use carrier_core::{json, Value};
use carrier_server::app::Foundation;
use carrier_server::plugins;

use crate::access::{Guarded, ADMINS_WRITE};
use crate::support::Api;

const KEY: &str = "sk-unit-test-management";

async fn rpc(api: &Api, token: &str, method: &str, params: Value) -> Value {
    let message = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let request = Request::post("/mcp/management")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"));
    api.send(request.body(Body::from(message.to_string())).unwrap()).await.expect(200)["result"].clone()
}

async fn answer(api: &Api, token: &str, tool: &str, arguments: Value) -> Value {
    rpc(api, token, "tools/call", json!({ "name": tool, "arguments": arguments })).await
}

/// The text of a call that worked.
#[track_caller]
fn text(answer: &Value) -> &str {
    assert_eq!(answer["isError"], false, "{answer}");
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert_eq!(answer["structuredContent"]["result"], text);
    text
}

async fn api() -> Api {
    Api::from(Foundation::memory(&[("MANAGEMENT_MCP_API_KEY", KEY)]).unwrap(), plugins::all()).await
}

#[tokio::test]
async fn it_offers_the_published_tools() {
    let api = api().await;
    let published: Value = serde_json::from_str(include_str!("../../src/plugins/management/tools.json")).unwrap();
    let published: Vec<Value> = published["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let (input, output) = (&t["inputSchema"], &t["outputSchema"]);
            json!({ "name": t["name"], "description": t["description"], "inputSchema": input, "outputSchema": output })
        })
        .collect();
    assert_eq!(rpc(&api, KEY, "tools/list", json!({})).await["tools"], json!(published));
}

#[tokio::test]
async fn nobody_gets_in_without_a_key_or_a_token() {
    let api = api().await;
    for token in [None, Some("sk-unit-test-other")] {
        let mut request =
            Request::post("/mcp/management").header("host", "localhost").header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        api.send(request.body(Body::from(list.to_string())).unwrap()).await.expect(401);
    }
    let off = Foundation::memory(&[("MANAGEMENT_MCP_API_KEY", KEY), ("MANAGEMENT_MCP_ENABLED", "false")]).unwrap();
    let off = Api::from(off, plugins::all()).await;
    assert!(!off.app.routes().iter().any(|route| route.path == "/mcp/management"));
}

/// Texts of the tools, in one session of an assistant.
#[tokio::test]
async fn an_assistant_builds_and_runs_a_workflow() {
    let api = api().await;
    let steps = json!([{ "id": "ask", "type": "human_approval", "message": "Go?" }]).to_string();
    let workflow = json!({ "workflow_id": "gate", "name": "Gate", "description": "Asks", "steps_json": steps });
    let agent = json!({ "agent_id": "coder", "name": "Coder", "description": "Writes" });
    let event = json!({ "event_id": "orders", "name": "Orders", "topic": "orders-v1" });
    let script = json!({ "script_id": "s", "name": "S", "code": "print(1)" });
    let shop = json!({
        "id": "shop", "name": "Shop", "base_url": "https://shop.example.com",
        "operations": [{ "name": "orders", "path": "/orders" }],
        "auth": { "type": "bearer", "token": "sk-unit-test-shop" },
    });
    api.post("/api/v1/datasources", shop).await.expect(201);
    let source = json!({
        "source_id": "other", "name": "Other", "base_url": "https://shop.example.com",
        "operations_json": "[{\"name\": \"orders\", \"path\": \"/orders\"}]",
        "auth_json": "{\"type\": \"bearer\", \"token\": \"sk-unit-test-shop\"}",
    });
    for (tool, arguments, expected) in [
        ("create_workflow", workflow.clone(), "Workflow 'gate' created"),
        ("create_workflow", workflow, "already exists"),
        ("list_workflows", json!({}), "**gate**"),
        ("create_agent", agent.clone(), "Agent 'coder' created."),
        ("create_agent", agent, "Agent 'coder' already exists. Use update_agent to modify it."),
        ("update_agent", json!({ "agent_id": "cod", "description": "Codes" }), "Agent 'coder' updated."),
        ("list_agents", json!({}), "- **coder** (Coder): Codes"),
        (
            "delete_agent",
            json!({ "agent_id": "cod" }),
            "Agent 'cod' not found. Use list_agents to see available agents.",
        ),
        ("create_event", event, "Event 'orders' created for topic 'orders-v1' (subscription created on first use)."),
        ("get_event", json!({ "event_id": "Orders" }), "Schema: (none — every message is accepted)"),
        ("list_pubsub_subscriptions", json!({}), "Pub/Sub triggers are disabled (PUBSUB_ENABLED is false)."),
        ("create_script", script, "Script 's' created"),
        ("create_datasource", source, "requires the 'admin' permission"),
        ("get_datasource", json!({ "source_id": "Shop" }), "Auth: bearer (secret values not shown)"),
        ("list_sheet_bindings", json!({ "source_id": "shop" }), "Data source 'shop' has no bindings."),
        ("get_sheet_binding", json!({ "name": "x", "source_id": "shop" }), "Binding 'x' not found on 'shop'."),
        ("delete_datasource", json!({ "source_id": "nope" }), "Data source 'nope' not found. Available: shop (Shop)"),
        ("create_runtime_pool", json!({ "pool_id": "p", "name": "P" }), "Runtime pool 'p' created."),
        ("get_runtime_pool", json!({ "pool_id": "q" }), "Runtime pool 'q' not found."),
        ("list_definition_repos", json!({}), "efinition repositories"),
        ("list_agent_concurrency", json!({}), "No agent runtime has a concurrency limit, holders or waiters."),
        ("list_concurrency_limits", json!({}), "No concurrency limits that you can see."),
        (
            "set_concurrency_limit",
            json!({ "kind": "workflow", "id": "Gate", "limit": 1 }),
            "At most 1 at once for workflow:gate; more queue.",
        ),
        (
            "set_concurrency_limit",
            json!({ "kind": "workflow", "id": "Gate", "limit": 2 }),
            "At most 2 at once for workflow:gate; more queue.",
        ),
        ("list_concurrency_limits", json!({ "kind": "workflow" }), "\"key\": \"workflow:gate\""),
        ("set_concurrency_limit", json!({ "kind": "runtime", "id": "r", "limit": 1 }), "A runtime limit needs agent"),
        (
            "delete_concurrency_limit",
            json!({ "kind": "workflow", "id": "Gate" }),
            "workflow:gate has no concurrency limit any more.",
        ),
        (
            "delete_concurrency_limit",
            json!({ "kind": "workflow", "id": "gate" }),
            "No concurrency limit 'workflow:gate'",
        ),
        ("delete_concurrency_limit", json!({ "kind": "agent", "id": "zzz" }), "No agent found matching 'zzz'."),
        ("who_am_i", json!({}), "Calling with the shared management API key"),
        ("post_message", json!({ "channel": "C1", "text": "hi" }), "messaging provider 'slack' is not configured"),
        ("get_run", json!({ "run_id": "nope" }), "Run 'nope' not found."),
    ] {
        let given = answer(&api, KEY, tool, arguments).await;
        assert!(text(&given).contains(expected), "{tool}: {given}");
        assert!(!given.to_string().contains("sk-unit-test-shop"), "{tool}");
    }
    let started = answer(&api, KEY, "run_workflow", json!({ "workflow_id": "Gate", "request": "go" })).await;
    let started: Value = serde_json::from_str(text(&started)).unwrap();
    assert_eq!((&started["__event__"], &started["workflow_name"]), (&json!("workflow_started"), &json!("Gate")));
    let run = started["run_id"].as_str().unwrap();
    let path = format!("/api/v1/workflows/runs/{run}");
    api.until(&path, "/status", "waiting_approval").await;
    let approved = answer(&api, KEY, "approve_run", json!({ "run_id": run })).await;
    assert_eq!(text(&approved), format!("Run {run} approved; resuming."));
    let done = api.until(&path, "/status", "completed").await;
    let given = &done["intermediate_outputs"]["approval_history"][0];
    assert_eq!((&given["approver_name"], &given["approver_source"]), (&json!("management-mcp"), &json!("mcp")));
}

#[tokio::test]
async fn a_failed_call_says_so() {
    let api = api().await;
    let unknown = answer(&api, KEY, "no_such_tool", json!({})).await;
    assert_eq!(unknown["isError"], true);
    let missing = answer(&api, KEY, "get_run", json!({})).await;
    assert_eq!(missing["content"][0]["text"], "Error executing tool get_run: run_id: Field required");
}

/// The permission of a tool, and what is private, hold for a signed-in user
/// as they do in the REST API.
#[tokio::test]
async fn a_user_has_their_own_permissions() {
    let guarded = Guarded::with(&[("MANAGEMENT_MCP_API_KEY", KEY)], plugins::all()).await;
    let (ann, bob, rea) =
        (guarded.token("ann", "WRITER"), guarded.token("bob", "WRITER"), guarded.token("rea", "READER"));
    let api = &guarded.api;
    let create = json!({
        "id": "mine", "name": "Mine", "visibility": "private",
        "steps": [{ "id": "ask", "type": "human_approval", "message": "Go?" }],
    });
    guarded.call(Some(&ann), "POST", "/api/v1/workflows", create).await.expect(201);
    let listed = answer(api, &ann, "list_workflows", json!({})).await;
    assert!(text(&listed).contains("mine"));
    for token in [&bob, &rea, &KEY.to_owned()] {
        let hidden = answer(api, token, "get_workflow", json!({ "workflow_id": "mine" })).await;
        assert!(text(&hidden).contains("not found"), "{hidden}");
    }
    let refused = answer(api, &rea, "delete_workflow", json!({ "workflow_id": "mine" })).await;
    assert_eq!(
        text(&refused),
        "Not permitted: this operation requires the 'delete' permission and the calling identity does not hold a role \
         that grants it."
    );
    let admin_only = answer(
        api,
        &ann,
        "create_datasource",
        json!({
            "source_id": "s", "name": "S", "base_url": "https://s.example.com", "operations_json": "[]",
        }),
    );
    assert!(text(&admin_only.await).contains("'admin' permission"));

    let shared = answer(
        api,
        &ann,
        "set_resource_visibility",
        json!({
            "kind": "workflow", "resource": "mine", "visibility": "public",
        }),
    );
    assert_eq!(text(&shared.await), "Workflow 'mine' is now public (was: private). Owner: ann.");
    let granted = answer(api, &ann, "list_resource_grants", json!({ "kind": "workflow", "resource": "mine" })).await;
    assert_eq!(text(&granted), "Workflow 'mine' is not shared beyond its visibility.");

    let started = answer(api, &bob, "run_workflow", json!({ "workflow_id": "mine", "request": "go" })).await;
    let started: Value = serde_json::from_str(text(&started)).unwrap();
    let run = started["run_id"].as_str().unwrap();
    for _ in 0..500 {
        let approved = answer(api, &bob, "approve_run", json!({ "run_id": run })).await;
        if text(&approved).contains("approved; resuming") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let path = format!("/api/v1/workflows/runs/{run}");
    let mut shown = Value::Null;
    for _ in 0..500 {
        shown = guarded.call(Some(&bob), "GET", &path, json!({})).await.expect(200);
        if shown["status"] == "completed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let given = &shown["intermediate_outputs"]["approval_history"][0];
    assert_eq!((&given["approver_id"], &given["approver_source"]), (&json!("bob"), &json!("mcp")), "{shown}");
}

/// The same as the wizard of the UI, for the same people.
#[tokio::test]
async fn an_administrators_assistant_sets_up_what_an_integration_ships() {
    let vars = [&ADMINS_WRITE[..], &[("MANAGEMENT_MCP_API_KEY", KEY)]].concat();
    let guarded = Guarded::with(&vars, plugins::all()).await;
    let (api, root, writer) = (&guarded.api, guarded.token("root", "ADMIN"), guarded.token("wri", "WRITER"));
    let github = json!({ "integration": "github" });
    let selection = json!({ "integration": "github", "setups": "review", "targets": "acme/api" });
    for (tool, arguments) in [
        ("list_integration_setups", &github),
        ("apply_integration_setups", &selection),
        ("skip_integration_setups", &github),
    ] {
        for token in [KEY, &writer] {
            let refused = answer(api, token, tool, arguments.clone()).await;
            assert!(text(&refused).contains("Only administrators of the github integration"), "{tool}: {refused}");
        }
    }
    let list = answer(api, &root, "list_integration_setups", github.clone()).await;
    let shown: Value = serde_json::from_str(text(&list)).unwrap();
    let keys: Vec<&str> = shown["setups"].as_array().unwrap().iter().map(|s| s["key"].as_str().unwrap()).collect();
    assert_eq!((keys, &shown["configured"]), (vec!["review", "autofix", "autobump", "forks"], &json!(false)));
    let refused = answer(api, &root, "apply_integration_setups", selection).await;
    assert!(text(&refused).contains("not configured"), "{refused}");
    // Without targets, which this one does not need.
    let forks = json!({ "integration": "github", "setups": "forks", "options_json": "{\"forks_mode\": \"auto\"}" });
    let refused = answer(api, &root, "apply_integration_setups", forks).await;
    assert!(text(&refused).contains("not configured"), "{refused}");
    let skipped = answer(api, &root, "skip_integration_setups", github).await;
    assert!(text(&skipped).contains("no longer suggested"));
}

/// An agent may hold the token of a person: a tool call with it is no proof that
/// they agreed, and neither is a link. The REST API takes the same token for the
/// person, as from the UI: it cannot tell the two apart.
#[tokio::test]
async fn what_takes_a_known_person_is_not_approved_by_a_tool() {
    let guarded = Guarded::with(&[("MANAGEMENT_MCP_API_KEY", KEY)], plugins::all()).await;
    let (api, bob) = (&guarded.api, guarded.token("bob", "WRITER"));
    let ask = json!({ "id": "ask", "type": "human_approval", "message": "Go?", "login_required": true });
    let workflow = json!({ "id": "wf", "name": "wf", "visibility": "public", "steps": [ask] });
    guarded.call(Some(&bob), "POST", "/api/v1/workflows", workflow).await.expect(201);
    let start = json!({ "workflow_id": "wf", "user_request": "go" });
    let run = guarded.call(Some(&bob), "POST", "/api/v1/workflows/runs", start).await.expect(200);
    let path = format!("/api/v1/workflows/runs/{}", run["id"].as_str().unwrap());
    let until = async |status: &str| {
        for _ in 0..500 {
            let shown = guarded.call(Some(&bob), "GET", &path, json!({})).await.expect(200);
            if shown["status"] == status {
                return shown;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("never {status}");
    };
    until("waiting_approval").await;
    for token in [KEY, bob.as_str()] {
        let refused = answer(api, token, "approve_run", json!({ "run_id": run["id"] })).await;
        assert!(refused.to_string().contains("sign in to carrier"), "{refused}");
    }
    let link = format!("/api/v1/callbacks/{}/approve", run["id"].as_str().unwrap());
    guarded.call(None, "GET", &link, json!({})).await.expect(403);
    let asked = until("waiting_approval").await["approval_request"].clone();
    let approve = format!("{path}/approve");
    for (request, why) in [(Value::Null, "`approval_request`"), (json!("another"), "not what the run asks now")] {
        let refused = guarded.call(Some(&bob), "POST", &approve, json!({ "request": request })).await.expect(409);
        assert!(refused.to_string().contains(why), "{refused}");
    }

    // `bob` is the very token the tool was refused with.
    let fine = json!({ "reason": "fine", "request": asked });
    guarded.call(Some(&bob), "POST", &approve, fine).await.expect(200);
    let shown = until("completed").await;
    let given = &shown["intermediate_outputs"]["approval_history"][0];
    assert_eq!((&given["verified"], &given["approver_id"]), (&json!(true), &json!("bob")), "{given}");
    assert_eq!(given["reason"], "fine");
}
