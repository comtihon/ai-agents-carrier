//! `/chat2` as its clients see it. The machine of the agent is not connected,
//! so messages wait; `carrier-chat` and `carrier-agents` test the turns.

use carrier_auth::directory::User;
use carrier_chat::{SessionState, StoredSession};
use carrier_core::model::{AgentDefinition, TeamRole};
use carrier_core::{json, Value};
use carrier_server::plugins;
use carrier_store::Store;

use crate::access::Guarded;
use crate::chat::CHAT_ON;

const SESSIONS: &str = "/api/v1/chat2/sessions";
const ASSISTANT: [&str; 8] = ["assistant", "questions", "drafts", "work", "interrupt", "queue", "notes", "authors"];
pub const ON: [(&str, &str); 7] = [
    ("CHAT_SESSIONS_ENABLED", "true"),
    CHAT_ON,
    ("AUTH_ACCESS_ROLES", "[\"DEV\", \"ADMIN\"]"),
    ("AUTH_READ_ROLES", "[\"DEV\", \"ADMIN\"]"),
    ("AUTH_WRITE_ROLES", "[\"DEV\", \"ADMIN\"]"),
    ("AUTH_DELETE_ROLES", "[\"DEV\", \"ADMIN\"]"),
    ("AUTH_CHAT_SESSION_ROLES", "[\"DEV\"]"),
];

struct World {
    guarded: Guarded,
    store: Store,
    anna: String,
    ben: String,
}

async fn world() -> World {
    let foundation = Guarded::foundation(&ON);
    let store = foundation.store.clone();
    let agent = |id: &str, more: Value| {
        let mut agent =
            json!({ "id": id, "name": id, "protocol": "acp", "default_runtime": "runner", "runner_id": "m" });
        agent.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        serde_json::from_value::<AgentDefinition>(agent).unwrap()
    };
    let agents = store.repository();
    agents.insert(&agent("coder", json!({}))).await.unwrap();
    agents.insert(&agent("hidden", json!({ "visibility": "private", "owner_id": "carl" }))).await.unwrap();
    agents.insert(&agent("pod", json!({ "default_runtime": "k8s" }))).await.unwrap();
    agents.insert(&agent("reds", json!({ "visibility": "team", "team_id": "red" }))).await.unwrap();
    let guarded = Guarded::on(foundation, plugins::all()).await;
    let (anna, ben) = (guarded.token("anna", "DEV"), guarded.token("ben", "DEV"));
    World { guarded, store, anna, ben }
}

impl World {
    async fn call(&self, token: &str, method: &str, path: &str, body: Value, status: u16) -> Value {
        self.guarded.call(Some(token), method, path, body).await.expect(status)
    }

    async fn session(&self) -> String {
        let made = self.call(&self.anna, "POST", SESSIONS, new("s1", "coder"), 201).await;
        made["session"]["id"].as_str().unwrap().to_owned()
    }
}

fn new(op: &str, agent: &str) -> Value {
    json!({ "op_id": op, "title": "Start-up", "goal": "Start faster", "agent": { "id": agent } })
}

#[tokio::test]
async fn a_session_exists_for_its_owner_only() {
    let world = world().await;
    let base = format!("{SESSIONS}/{}", world.session().await);
    let sent = json!({ "op_id": "m1", "text": "build" });
    let entry = world.call(&world.anna, "POST", &format!("{base}/messages"), sent.clone(), 200).await;
    let entry = entry["id"].as_str().unwrap();
    let cursor = world.call(&world.anna, "GET", &base, Value::Null, 200).await["cursor"].clone();
    let cursor = cursor.as_str().unwrap();

    let none = Value::Null;
    let requests = [
        ("GET", String::new(), none.clone()),
        ("PATCH", String::new(), json!({ "title": "Mine" })),
        ("DELETE", String::new(), none.clone()),
        ("GET", "/entries".into(), none.clone()),
        ("GET", format!("/entries/{entry}/output"), none.clone()),
        ("GET", format!("/events?cursor={cursor}"), none),
        ("POST", "/messages".into(), sent),
        ("POST", "/interrupt".into(), json!({ "op_id": "x1" })),
        ("POST", "/answers".into(), json!({ "op_id": "x2", "entry": entry, "answer": "allow" })),
        ("POST", "/seen".into(), json!({ "op_id": "x3", "pos": 1, "plan_rev": 1 })),
    ];
    let admin = world.guarded.token("root", "ADMIN");
    for (method, path, body) in requests {
        world.call(&world.ben, method, &format!("{base}{path}"), body.clone(), 404).await;
        world.call(&admin, method, &format!("{base}{path}"), body, 404).await;
    }
    assert_eq!(world.call(&world.ben, "GET", SESSIONS, Value::Null, 200).await, json!([]));
    let mine = world.call(&world.anna, "GET", SESSIONS, Value::Null, 200).await;
    assert_eq!((mine.as_array().unwrap().len(), &mine[0]["title"]), (1, &json!("Start-up")));
    assert_eq!(mine[0]["owner"], json!({ "id": "anna", "name": "anna" }));
}

#[tokio::test]
async fn a_repeated_request_changes_nothing() {
    let world = world().await;
    let id = world.session().await;
    assert_eq!(world.session().await, id);
    world
        .call(&world.anna, "POST", SESSIONS, json!({ "op_id": "s1", "title": "x", "agent": { "id": "coder" } }), 409)
        .await;

    let path = format!("{SESSIONS}/{id}/messages");
    let message = |text: &str| json!({ "op_id": "m1", "text": text });
    let first = world.call(&world.anna, "POST", &path, message("build"), 200).await;
    assert_eq!(world.call(&world.anna, "POST", &path, message("build"), 200).await, first);
    world.call(&world.anna, "POST", &path, message("other"), 409).await;
    let path = format!("{SESSIONS}/{id}/entries?after=0&limit=5");
    let entries = world.call(&world.anna, "GET", &path, Value::Null, 200).await;
    assert_eq!(entries.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_session_is_read_changed_and_closed() {
    let world = world().await;
    let base = format!("{SESSIONS}/{}", world.session().await);
    let (anna, none) = (&world.anna, Value::Null);
    let changed = world.call(anna, "PATCH", &base, json!({ "title": "New", "model": "opus" }), 200).await;
    assert_eq!((&changed["title"], &changed["agent"]["model"]), (&json!("New"), &json!("opus")));
    let text = json!({ "op_id": "m1", "text": "line\none" });
    let entry = world.call(anna, "POST", &format!("{base}/messages"), text, 200).await;
    assert_eq!(entry["delivery"], "queued");
    let output = format!("{base}/entries/{}/output", entry["id"].as_str().unwrap());
    let reply = world.guarded.call(Some(anna), "GET", &output, none.clone()).await;
    assert!(reply.headers["content-type"].to_str().unwrap().starts_with("text/plain"));
    assert_eq!(reply.bytes, b"line\none");

    world.call(anna, "POST", &format!("{base}/interrupt"), json!({ "op_id": "i1" }), 204).await;
    world.call(anna, "POST", &format!("{base}/seen"), json!({ "op_id": "r1", "pos": 1, "plan_rev": 0 }), 204).await;
    world.call(anna, "POST", &format!("{base}/seen"), json!({ "op_id": "r1" }), 422).await;
    world.call(anna, "GET", &format!("{base}/events"), none.clone(), 422).await;
    let shown = world.call(anna, "GET", &base, none.clone(), 200).await;
    assert_eq!(shown["session"]["last_seen"]["anna"]["pos"], 1);
    assert_eq!(shown["session"]["open_entries"], json!([]));

    world.call(anna, "DELETE", &base, none.clone(), 204).await;
    assert_eq!(world.call(anna, "GET", &base, none, 200).await["session"]["state"], "closed");
    world.call(anna, "POST", &format!("{base}/messages"), json!({ "op_id": "m2", "text": "hi" }), 409).await;
}

#[tokio::test]
async fn only_visible_agents_on_machines_can_be_used() {
    let world = world().await;
    let agents = world.call(&world.anna, "GET", "/api/v1/chat2/agents", Value::Null, 200).await;
    let ids: Vec<_> = agents.as_array().unwrap().iter().map(|agent| agent["id"].as_str().unwrap()).collect();
    assert_eq!((ids, &agents[0]["can_start"]), (vec!["coder"], &json!(false)));
    world.call(&world.anna, "POST", SESSIONS, new("a", "hidden"), 404).await;
    world.call(&world.anna, "POST", SESSIONS, new("b", "nobody"), 404).await;
    world.call(&world.anna, "POST", SESSIONS, new("c", "pod"), 422).await;
}

/// The person is not there when a message that waited is sent: what is stored
/// about them and the agent decides.
#[tokio::test]
async fn a_waiting_message_needs_access_to_the_agent_as_it_is_then() {
    let world = world().await;
    let users = world.store.repository::<User>();
    let join = |team: Option<&'static str>| {
        let users = users.clone();
        async move {
            let mut anna = users.get("anna").await.unwrap().unwrap();
            (anna.team_id, anna.team_role) = (team.map(str::to_owned), team.map(|_| TeamRole::Member));
            users.put(&anna).await.unwrap();
        }
    };
    world.call(&world.anna, "GET", SESSIONS, Value::Null, 200).await;
    join(Some("red")).await;
    let mut sessions = Vec::new();
    for (op, agent) in [("s1", "coder"), ("s2", "reds")] {
        let made = world.call(&world.anna, "POST", SESSIONS, new(op, agent), 201).await;
        let base = format!("{SESSIONS}/{}", made["session"]["id"].as_str().unwrap());
        let text = json!({ "op_id": "m1", "text": "build" });
        world.call(&world.anna, "POST", &format!("{base}/messages"), text, 200).await;
        sessions.push(base);
    }
    join(None).await;

    let running = world.guarded.api.app.start().await.unwrap();
    // The first gets as far as the machine, which does not exist.
    for (base, why) in sessions.iter().zip(["the machine of agent 'coder'", "you may not use the agent now"]) {
        let path = format!("{base}/entries?after=1");
        let told = async {
            loop {
                let entries = world.call(&world.anna, "GET", &path, Value::Null, 200).await;
                if let Some(text) = entries[0]["text"].as_str() {
                    return text.to_owned();
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let told = tokio::time::timeout(std::time::Duration::from_secs(20), told).await.unwrap();
        assert!(told.contains(why), "{told}");
    }
    running.stop().await;
}

/// A role that was taken away while the message waited, as far as carrier knows.
#[tokio::test]
async fn a_waiting_message_needs_the_role_as_well() {
    let world = world().await;
    let base = format!("{SESSIONS}/{}", world.session().await);
    let text = json!({ "op_id": "m1", "text": "build" });
    world.call(&world.anna, "POST", &format!("{base}/messages"), text, 200).await;
    let users = world.store.repository::<User>();
    let mut anna = users.get("anna").await.unwrap().unwrap();
    anna.roles = Some(vec!["ADMIN".into()]);
    users.put(&anna).await.unwrap();

    let running = world.guarded.api.app.start().await.unwrap();
    let sessions = world.store.repository::<StoredSession>();
    let told = async {
        loop {
            if sessions.list().await.unwrap()[0].session.state == SessionState::Failed {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), told).await.unwrap();
    let entries = world.call(&world.anna, "GET", &format!("{base}/entries?after=1"), Value::Null, 200).await;
    assert!(entries[0]["text"].as_str().unwrap().contains("you may not use the agent now"), "{entries}");
    let whole = world.call(&world.anna, "GET", &format!("{base}/entries"), Value::Null, 200).await;
    assert_eq!(whole.as_array().unwrap().len(), 2, "without a position, the newest: {whole}");
    let newest = world.call(&world.anna, "GET", &format!("{base}/entries?limit=1"), Value::Null, 200).await;
    assert_eq!(newest, entries);
    running.stop().await;
}

/// The stream is opened by hand: it does not end by itself.
#[tokio::test]
async fn live_changes_are_server_sent_events() {
    use futures::StreamExt;
    use tower::ServiceExt;

    let world = world().await;
    let base = format!("{SESSIONS}/{}", world.session().await);
    let cursor = world.call(&world.anna, "GET", &base, Value::Null, 200).await["cursor"].clone();
    let request = axum::http::Request::builder()
        .uri(format!("{base}/events?cursor={}", cursor.as_str().unwrap()))
        .header("authorization", format!("Bearer {}", world.anna))
        .body(axum::body::Body::empty())
        .unwrap();
    let response = world.guarded.api.app.router().oneshot(request).await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream; charset=utf-8");
    let message = json!({ "op_id": "m1", "text": "build" });
    world.call(&world.anna, "POST", &format!("{base}/messages"), message, 200).await;
    let mut body = response.into_body().into_data_stream();
    let first = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
    let (id, data) = first.split("\n\n").next().unwrap().split_once("\ndata: ").unwrap();
    assert!(id.starts_with("id: ") && id.contains('.'), "{id}");
    let event: Value = serde_json::from_str(data).unwrap();
    assert_eq!((&event["event"], &event["data"]["text"]), (&json!("entry"), &json!("build")));
}

#[tokio::test]
async fn what_works_is_told_and_switched_off_by_default() {
    let world = world().await;
    let can = world.call(&world.anna, "GET", "/api/v1/chat2/capabilities", Value::Null, 200).await;
    let features = ["assistant", "questions", "drafts", "work", "agents", "permissions", "model", "interrupt", "queue"];
    let features = [&features[..], &["notes", "authors"]].concat();
    let expected = json!({
        "user_id": "anna", "features": features, "visibility": ["private", "public"], "teams": [],
    });
    assert_eq!(can, expected);

    let off = Guarded::with(&ON[1..], plugins::all()).await;
    let anna = off.token("anna", "DEV");
    let can = off.call(Some(&anna), "GET", "/api/v1/chat2/capabilities", Value::Null).await.expect(200);
    assert_eq!(can["features"], json!(ASSISTANT));
    off.call(Some(&anna), "POST", SESSIONS, new("s1", "coder")).await.expect(503);
    assert_eq!(off.call(Some(&anna), "GET", "/api/v1/chat2/agents", Value::Null).await.expect(200), json!([]));
}

/// Who may use the assistant may not use machines by that.
#[tokio::test]
async fn a_session_on_a_machine_takes_its_own_role() {
    let world = world().await;
    let admin = world.guarded.token("root", "ADMIN");
    let can = world.call(&admin, "GET", "/api/v1/chat2/capabilities", Value::Null, 200).await;
    assert_eq!(can["features"], json!(ASSISTANT));
    assert_eq!(world.call(&admin, "GET", "/api/v1/chat2/agents", Value::Null, 200).await, json!([]));
    world.call(&admin, "POST", SESSIONS, new("s1", "coder"), 403).await;

    // Hers from the time when she had the role.
    let base = format!("{SESSIONS}/{}", world.session().await);
    let without = world.guarded.token("anna", "ADMIN");
    world.call(&without, "GET", &base, Value::Null, 403).await;
    world.call(&without, "POST", &format!("{base}/messages"), json!({ "op_id": "m1", "text": "x" }), 403).await;
    assert_eq!(world.call(&without, "GET", SESSIONS, Value::Null, 200).await, json!([]));
}
