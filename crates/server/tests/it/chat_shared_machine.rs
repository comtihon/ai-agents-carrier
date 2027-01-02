//! What an agent on a connected machine gets to read in a chat of several
//! people, over the sockets a real machine opens.

use std::time::Duration;

use carrier_core::{json, Value};
use carrier_server::plugins;
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message;

use crate::access::Guarded;
use crate::agents::{connected_by, dial, serve, Served, Socket};
use crate::chat_sessions::ON;
use crate::chat_shared::team_in;
use crate::chat_world::SESSIONS;

const SOON: Duration = Duration::from_secs(20);

async fn say(socket: &mut Socket, message: Value) {
    socket.send(Message::text(message.to_string())).await.unwrap();
}

/// The next request of carrier; `None` when the connection is over.
async fn asked(socket: &mut Socket) -> Option<Value> {
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else { continue };
        let message: Value = serde_json::from_str(&text).unwrap();
        if message["method"].is_string() && !message["id"].is_null() {
            return Some(message);
        }
    }
    None
}

/// An agent that ends each turn at once, and passes on what it was told.
async fn agent(mut data: Socket, prompts: UnboundedSender<String>) {
    while let Some(ask) = asked(&mut data).await {
        let result = match ask["method"].as_str().unwrap() {
            "session/new" => json!({ "sessionId": "s" }),
            "session/prompt" => {
                let _ = prompts.send(ask["params"]["prompt"][0]["text"].as_str().unwrap().to_owned());
                json!({ "stopReason": "end_turn" })
            }
            _ => json!({}),
        };
        say(&mut data, json!({ "jsonrpc": "2.0", "id": ask["id"], "result": result })).await;
    }
}

/// Connect the machine with the credential `token`; what its agent is told.
async fn machine(served: &Served, token: String) -> UnboundedReceiver<String> {
    let mut control = dial(&served.address, "/connect", &token).await.unwrap();
    let hello = json!({ "agents": ["fake"], "workspace": "/w" });
    say(&mut control, json!({ "jsonrpc": "2.0", "id": "register", "method": "_proxy/register", "params": hello }))
        .await;
    let (heard, prompts) = unbounded_channel();
    let address = served.address.clone();
    tokio::spawn(async move {
        while let Some(ask) = asked(&mut control).await {
            say(&mut control, json!({ "jsonrpc": "2.0", "id": ask["id"], "result": {} })).await;
            if ask["method"] == "_proxy/open" {
                let path = format!("/connect/connections/{}", ask["params"]["connection_id"].as_str().unwrap());
                tokio::spawn(agent(dial(&address, &path, &token).await.unwrap(), heard.clone()));
            }
        }
    });
    prompts
}

async fn post(served: &Served, token: &str, path: &str, body: Value) -> Value {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = http.post(format!("http://{}{path}", served.address)).bearer_auth(token);
    let reply = request.header("content-type", "application/json").body(body.to_string()).send().await.unwrap();
    let (status, text) = (reply.status(), reply.text().await.unwrap());
    assert!(status.is_success(), "{path}: {status} {text}");
    serde_json::from_str(&text).unwrap()
}

/// From the first message of a guest on, the agent is told who wrote each.
#[tokio::test]
async fn an_agent_on_a_machine_is_told_who_wrote_once_there_are_several() {
    let vars = [&ON[..], &[("ACP_RUNNER_ENROLL_ROLES", "[\"DEV\"]")]].concat();
    let guarded = Guarded::with(&vars, plugins::all()).await;
    let [ann, bob] = [("ann", "Ann Lee"), ("bob", "Bob Ray")].map(|(id, name)| guarded.token_of(id, "DEV", Some(name)));
    team_in(&guarded.api.app.services.directory, "Reds", &["ann", "bob"]).await;
    let (_, credential) = connected_by(&guarded.api, Some(&ann), "team").await;
    let agents = guarded.call(Some(&ann), "GET", "/api/v1/chat2/agents", Value::Null).await.expect(200);
    let served = serve(guarded.api.app).await;
    let mut prompts = machine(&served, credential).await;

    let new = json!({ "op_id": "new", "visibility": "team", "agent": { "id": agents[0]["id"] } });
    let made = post(&served, &ann, SESSIONS, new).await;
    let messages = format!("{SESSIONS}/{}/messages", made["session"]["id"].as_str().unwrap());
    let mut told = async |token: &str, text: &str| {
        post(&served, token, &messages, json!({ "op_id": text, "text": text })).await;
        tokio::time::timeout(SOON, prompts.recv()).await.expect("the agent is told").unwrap()
    };

    // Its instructions may come before the first message.
    let first = told(&ann, "one").await;
    assert!(first.ends_with("one") && !first.contains("\"message\""), "{first}");
    for (token, text, id, name) in [(&bob, "two", "bob", "Bob Ray"), (&ann, "three", "ann", "Ann Lee")] {
        let prompt = told(token, text).await;
        let (preface, message) = prompt.split_once("\n\n").unwrap_or_else(|| panic!("nobody is named: {prompt}"));
        assert!(preface.starts_with("Several people write to you here."), "{preface}");
        assert!(!message.contains('\n'), "{message}");
        let message: Value = serde_json::from_str(message).unwrap();
        assert_eq!(message, json!({ "from": { "id": id, "name": name }, "message": text }));
    }
}
