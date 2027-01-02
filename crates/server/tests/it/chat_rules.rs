//! What super admins set for the chat, the list of conversations, and the
//! drafts it makes.

use std::time::Duration;

use carrier_core::model::AgentDefinition;
use carrier_core::ports::{Usage, UsageKind};
use carrier_core::{json, Value};
use carrier_usage::Window;
use chrono::Utc;

use crate::access::{Guarded, ADMINS_WRITE};
use crate::chat::{calls, events, plugins, text, Script, CHAT_ON};

const SETTINGS: &str = "/api/v1/settings/chat";

struct World {
    script: Script,
    guarded: Guarded,
}

impl World {
    async fn new() -> Self {
        let script = Script::default();
        let vars = [&ADMINS_WRITE[..], &[CHAT_ON]].concat();
        let guarded = Guarded::with(&vars, plugins(&script)).await;
        Self { script, guarded }
    }

    async fn call(&self, who: &str, method: &str, path: &str, body: Value, status: u16) -> Value {
        let role = if who == "ada" { "ADMIN" } else { "WRITER" };
        let token = self.guarded.token(who, role);
        self.guarded.call(Some(&token), method, path, body).await.expect(status)
    }

    async fn get(&self, who: &str, path: &str) -> Value {
        self.call(who, "GET", path, json!({}), 200).await
    }

    async fn set(&self, value: Value) {
        self.call("ada", "PUT", SETTINGS, json!({ "value": value }), 200).await;
    }

    async fn say(&self, who: &str, thread: &str, message: &str) -> Vec<Value> {
        let token = self.guarded.token(who, "WRITER");
        let body = json!({ "message": message, "thread_id": thread });
        events(self.guarded.call(Some(&token), "POST", "/api/v1/chat", body).await)
    }

    fn offered(&self) -> Vec<String> {
        self.script.last().tools.into_iter().map(|tool| tool.name).collect()
    }
}

#[tokio::test]
async fn a_model_can_be_chosen_and_only_one_that_exists() {
    let world = World::new().await;
    world.set(json!({ "engine": { "kind": "llm", "provider": "m", "model": "large" } })).await;
    world.script.next(vec![text("Hi")]);
    world.say("ann", "t", "hello").await;
    assert_eq!(world.script.last().model.as_deref(), Some("large"));
    for engine in [
        json!({ "kind": "llm", "provider": "none" }),
        json!({ "kind": "agent", "agent_id": "none" }),
        json!({ "kind": "runtime", "runner_id": "none" }),
        json!({ "kind": "runtime" }),
    ] {
        let value = json!({ "value": { "teams": [{ "team_id": "t", "engine": engine }] } });
        world.call("ada", "PUT", SETTINGS, value, 422).await;
    }
    world.call("ann", "GET", SETTINGS, json!({}), 403).await;
}

#[tokio::test]
async fn tools_that_are_not_allowed_are_neither_offered_nor_run() {
    let world = World::new().await;
    let groups = world.get("ada", "/api/v1/chat/tools").await["groups"].clone();
    let group = |id: &str| groups.as_array().unwrap().iter().find(|group| group["id"] == id).cloned();
    assert!(group("workflows").unwrap()["tools"].to_string().contains("update_workflow"), "{groups}");
    assert!(group("jira_search").is_some() && group("datasource_operations").is_some(), "{groups}");
    world.call("ann", "GET", "/api/v1/chat/tools", json!({}), 403).await;

    let users = json!([{ "user_id": "ann", "tools": ["workflows", "jira_search"] }, { "user_id": "bob", "tools": [] }]);
    world.set(json!({ "users": users })).await;
    world.script.next(vec![calls("", &[("list_runs", json!({})), ("jira_search", json!({}))]), text("Ok")]);
    world.say("ann", "a", "go").await;
    let results = world.script.results();
    assert!(results[0].contains("does not allow list_runs"), "{results:?}");
    assert_eq!(results[1], "jira_search was called");
    let offered = world.offered();
    let has = |name: &str| offered.iter().any(|known| known == name);
    assert!(has("update_workflow") && has("ask_user") && !has("list_runs") && !has("create_agent"), "{offered:?}");

    world.script.next(vec![text("Ok"), text("Ok")]);
    world.say("bob", "b", "go").await;
    assert_eq!(world.offered(), ["ask_user"]);
    world.say("cid", "c", "go").await;
    assert!(world.offered().len() > 50);
}

#[tokio::test]
async fn a_cap_warns_and_then_blocks_new_messages() {
    let world = World::new().await;
    let caps = |user: &str, caps: Value| json!({ "user_id": user, "caps": caps });
    let prices = json!([{ "model": "m", "input": 1000.0, "output": 2000.0 }]);
    let users =
        json!([caps("ann", json!({ "messages": 5 })), caps("bob", json!({ "period": "month", "cost_usd": 1.0 }))]);
    world.set(json!({ "users": users, "prices": prices })).await;
    *world.script.usage.lock().unwrap() = Usage { input_tokens: 200, output_tokens: 400, ..Usage::default() };

    world.script.next(vec![text("1"); 5]);
    for number in 1..=5 {
        let said = world.say("ann", "a", "go").await;
        let kinds: Vec<_> = said.iter().map(|event| event["type"].as_str().unwrap()).collect();
        let expected = if number < 4 { vec!["token", "done"] } else { vec!["token", "usage_warning", "done"] };
        assert_eq!(kinds, expected, "message {number}");
    }
    let refused = world.say("ann", "a", "go").await;
    assert_eq!((refused.len(), &refused[0]["code"]), (1, &json!("chat_limit")), "{refused:?}");
    assert!(refused[0]["resets_at"].as_str().unwrap().ends_with("T00:00:00Z"), "{refused:?}");
    let own = world.get("ann", "/api/v1/chat/usage").await;
    assert_eq!((&own["blocked"], &own["usage"][0]["used"]["tokens"]), (&json!(true), &json!(3000)));

    // An answer that goes over the cap is finished.
    world.script.next(vec![text("dear")]);
    assert_eq!(world.say("bob", "b", "go").await[0]["content"], "dear");
    assert_eq!(world.say("bob", "b", "go").await[0]["code"], "chat_limit");
    let all = world.get("ada", "/api/v1/chat/usage/all").await["usage"].clone();
    let bob = all.as_array().unwrap().iter().find(|entry| entry["id"] == "bob").unwrap();
    assert_eq!(
        (&bob["used"]["cost_usd"], &bob["state"], &bob["period"]),
        (&json!(1.0), &json!("blocked"), &json!("month"))
    );
    world.call("ann", "GET", "/api/v1/chat/usage/all", json!({}), 403).await;
}

#[tokio::test]
async fn what_people_chat_is_in_no_statistic_of_others() {
    let world = World::new().await;
    world.script.next(vec![text("Hi")]);
    world.say("ann", "t", "hello").await;
    let window = Window { from: Utc::now() - chrono::TimeDelta::hours(1), to: Utc::now(), hourly: true };
    let counted = world.guarded.api.app.services.usage.read(&UsageKind::ALL, &window).await.unwrap();
    assert_eq!(counted.len(), 1, "{counted:?}");
    let (key, count) = (&counted[0].key, &counted[0].count);
    assert_eq!((key.kind, key.user_id.as_deref(), &key.workflow_id), (UsageKind::Chat, Some("ann"), &None));
    assert_eq!((count.input_tokens, count.cached_input_tokens, count.output_tokens), (10, 3, 2));
}

/// Runs wait in the queue of an agent for hours; people who chat are told.
#[tokio::test]
async fn whoever_chats_is_told_that_the_agent_is_busy() {
    let guarded =
        Guarded::on(Guarded::foundation(&[&ADMINS_WRITE[..], &[CHAT_ON]].concat()), carrier_server::plugins::all())
            .await;
    let world = World { script: Script::default(), guarded };
    let store = &world.guarded.api.app.services.store;
    let agent =
        json!({ "id": "helper", "name": "Helper", "visibility": "private", "owner_id": "ada", "max_concurrency": 1 });
    store.repository::<AgentDefinition>().put(&serde_json::from_value(agent).unwrap()).await.unwrap();
    let (leases, day) = (store.leases(), Duration::from_secs(24 * 3600));
    assert!(leases.acquire("agent:helper", "a-run", 1, day, Utc::now()).await.unwrap());
    world.set(json!({ "engine": { "kind": "agent", "agent_id": "helper" } })).await;
    // Whoever signs the tokens is known now, so nothing is left to wait for
    // but timers.
    tokio::time::pause();
    let said = world.say("ann", "t", "hello").await;
    let told = said.last().unwrap()["message"].as_str().unwrap();
    assert!(told.contains("is busy") && !told.contains("helper"), "{said:?}");
    let (held, queued) = leases.inspect("agent:helper").await.unwrap();
    assert_eq!((held.len(), held[0].holder.as_str(), queued.len()), (1, "a-run", 0));
    let left = store.repository::<carrier_agents::model::AgentTaskRecord>().list().await.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(world.get("ann", "/api/v1/chat/threads/t").await["status"], "failed");
}

#[tokio::test]
async fn people_see_how_their_own_conversations_stand() {
    let world = World::new().await;
    let begun = world.call("ann", "POST", "/api/v1/chat/threads", json!({}), 201).await;
    assert_eq!((&begun["status"], &begun["title"]), (&json!("not_started"), &json!("")));
    world.script.next(vec![text("Hi"), calls("", &[("ask_user", json!({ "questions": ["Which?"] }))])]);
    world.say("ann", begun["id"].as_str().unwrap(), "Say hi\nplease").await;
    world.say("ann", "asks", "Do it").await;
    world.say("ann", "fails", "Break").await;
    let threads = world.get("ann", "/api/v1/chat/threads").await["threads"].clone();
    let shown: Vec<_> = threads.as_array().unwrap().iter().map(|t| (t["title"].clone(), t["status"].clone())).collect();
    let expected = [("Break", "failed"), ("Do it", "waiting_for_input"), ("Say hi", "finished")];
    assert_eq!(shown, expected.map(|(title, status)| (json!(title), json!(status))));

    let asks = world.get("ann", "/api/v1/chat/threads/asks").await;
    assert_eq!(asks["questions"], json!(["Which?"]));
    assert_eq!(asks["messages"][0], json!({ "role": "user", "content": "Do it", "tools": [] }));
    let renamed = world.call("ann", "PUT", "/api/v1/chat/threads/asks", json!({ "title": "Mine" }), 200).await;
    assert_eq!(renamed["title"], "Mine");
    assert_eq!(world.get("bob", "/api/v1/chat/threads").await["threads"], json!([]));
    for (method, body) in [("GET", json!({})), ("PUT", json!({ "title": "x" })), ("DELETE", json!({}))] {
        world.call("bob", method, "/api/v1/chat/threads/asks", body, 404).await;
    }
    world.call("ann", "DELETE", "/api/v1/chat/threads/asks", json!({}), 204).await;
    world.call("ann", "GET", "/api/v1/chat/threads/asks", json!({}), 404).await;
}

fn step(id: &str) -> Value {
    json!({ "id": id, "type": "human_approval", "message": "Go?" })
}

#[tokio::test]
async fn the_chat_drafts_a_workflow_and_its_user_publishes_it() {
    let world = World::new().await;
    let live = json!({ "id": "wf", "name": "W", "steps": [step("a")], "visibility": "public" });
    world.call("ann", "POST", "/api/v1/workflows", live, 201).await;
    let steps = json!([step("a"), step("b")]).to_string();
    let change = json!({ "workflow_id": "wf", "steps_json": steps, "message": "Add a second question" });
    world.script.next(vec![calls("", &[("update_workflow", change)]), text("Look at it.")]);
    let said = world.say("ann", "t", "add one").await;
    assert_eq!(said[0]["type"], "workflow_draft", "{said:?}");
    assert_eq!((&said[0]["message"], &said[0]["revision"]), (&json!("Add a second question"), &json!(1)));
    let changes = said[0]["changes"].as_array().unwrap();
    assert!(changes.contains(&json!({ "in": "steps", "step_id": "b", "change": "added" })), "{changes:?}");
    assert_eq!(said[0]["definition"]["steps"].as_array().unwrap().len(), 2);
    assert!(world.script.results()[0].contains("until the user publishes"), "{:?}", world.script.results());

    let path = "/api/v1/drafts/workflows/wf";
    let steps = |of: &Value| of["steps"].as_array().unwrap().len();
    assert_eq!(steps(&world.get("ann", "/api/v1/workflows/wf").await), 1);
    let draft = world.get("ann", path).await;
    assert_eq!((&draft["problems"], &draft["notes"][0]["text"]), (&json!([]), &json!("Add a second question")));
    let threads = world.get("ann", "/api/v1/chat/threads").await;
    assert_eq!(threads["threads"][0]["workflows"], json!(["wf"]));
    world.call("bob", "GET", path, json!({}), 404).await;
    world.call("bob", "PUT", path, json!({ "definition": { "name": "Mine" } }), 403).await;

    // The user goes on in the canvas, on what they saw.
    let rename = json!({ "definition": { "name": "Two" }, "revision": 1 });
    assert_eq!(world.call("ann", "PUT", path, rename.clone(), 200).await["revision"], 2);
    world.call("ann", "PUT", path, rename, 409).await;
    world.call("ann", "PUT", path, json!({ "definition": { "grants": [] } }), 422).await;

    // Somebody changed the live one meanwhile.
    let other = json!({ "name": "Other", "steps": [step("a")] });
    world.call("ann", "PUT", "/api/v1/workflows/wf", other, 200).await;
    assert_eq!(world.get("ann", path).await["live_changed"], true);
    world.call("ann", "POST", &format!("{path}/publish"), json!({}), 409).await;
    let published = world.call("ann", "POST", &format!("{path}/publish"), json!({ "overwrite": true }), 200).await;
    assert_eq!((steps(&published), &published["name"]), (2, &json!("Two")));
    world.call("ann", "GET", path, json!({}), 404).await;
}

#[tokio::test]
async fn a_new_workflow_does_not_exist_before_it_is_published() {
    let world = World::new().await;
    let create = json!({ "workflow_id": "new", "name": "New", "description": "", "steps_json": "[]" });
    let steps = json!([{ "id": "a", "type": "no_such_type" }]).to_string();
    let broken = json!({ "workflow_id": "new", "steps_json": steps });
    let read = json!({ "workflow_id": "new" });
    let tools = [("create_workflow", create), ("update_workflow", broken), ("get_workflow", read)];
    world.script.next(vec![calls("", &tools), text("Done")]);
    let said = world.say("ann", "t", "make one").await;
    let messages: Vec<_> = said.iter().filter_map(|event| event["message"].as_str()).collect();
    assert_eq!(messages.last(), Some(&"Add a"), "{said:?}");
    let results = world.script.results();
    assert!(results[1].contains("step 'a'"), "{results:?}");
    assert!(results[2].contains("does not exist yet") && results[2].contains("no_such_type"), "{results:?}");
    world.call("ann", "GET", "/api/v1/workflows/new", json!({}), 404).await;
    world.call("ann", "POST", "/api/v1/drafts/workflows/new/publish", json!({}), 422).await;

    let fixed = json!({ "definition": { "steps": [step("a")] } });
    world.call("ann", "PUT", "/api/v1/drafts/workflows/new", fixed, 200).await;
    let drafts = world.get("ann", "/api/v1/drafts/workflows").await;
    assert_eq!((&drafts["drafts"][0]["workflow_id"], &drafts["drafts"][0]["is_new"]), (&json!("new"), &json!(true)));
    world.call("ann", "POST", "/api/v1/drafts/workflows/new/publish", json!({}), 200).await;
    assert_eq!(world.get("ann", "/api/v1/workflows/new").await["name"], "New");
    world.call("ann", "DELETE", "/api/v1/drafts/workflows/new", json!({}), 404).await;
}

#[tokio::test]
async fn nobody_becomes_an_approver_through_a_draft() {
    let world = World::new().await;
    let live = json!({ "id": "wf", "name": "W", "steps": [step("a")], "visibility": "public", "approvers": ["bob"] });
    world.call("ann", "POST", "/api/v1/workflows", live, 201).await;
    let path = "/api/v1/drafts/workflows/wf";
    let publish = format!("{path}/publish");
    let names_ann = json!({ "definition": { "approvers": ["bob", "ann"] } });

    // Written before she was limited, published after.
    world.call("ann", "PUT", path, names_ann.clone(), 200).await;
    world.call("ada", "PUT", "/api/v1/users/ann/approvals", json!({ "level": "personal" }), 200).await;
    world.call("ann", "POST", &publish, json!({}), 403).await;
    world.call("ann", "POST", &publish, json!({ "overwrite": true }), 403).await;
    world.call("ann", "DELETE", path, json!({}), 204).await;

    let mut asks_ann = step("a");
    asks_ann["approvers"] = json!(["ann"]);
    for definition in [names_ann, json!({ "definition": { "steps": [asks_ann] } })] {
        world.call("ann", "PUT", path, definition, 403).await;
    }

    // Who is named already stays so.
    let draft = world.call("ann", "PUT", path, json!({ "definition": { "name": "Two" } }), 200).await;
    assert_eq!(draft["definition"]["approvers"], json!(["bob"]));
    let limit = json!({ "definition": { "max_concurrency": 2 } });
    assert_eq!(world.call("ann", "PUT", path, limit, 200).await["definition"]["max_concurrency"], 2);
    let published = world.call("ann", "POST", &publish, json!({}), 200).await;
    assert_eq!((&published["name"], &published["approvers"]), (&json!("Two"), &json!(["bob"])));
    assert_eq!(published["max_concurrency"], 2);

    // A draft keeps the limit of the live one, until it says there is none.
    for (change, limit) in [(json!({ "name": "Three" }), json!(2)), (json!({ "max_concurrency": null }), Value::Null)] {
        let draft = world.call("ann", "PUT", path, json!({ "definition": change }), 200).await;
        assert_eq!(draft["definition"]["max_concurrency"], limit);
        assert_eq!(world.call("ann", "POST", &publish, json!({}), 200).await["max_concurrency"], limit);
        assert_eq!(world.get("ann", "/api/v1/workflows/wf").await["max_concurrency"], limit);
    }
}
