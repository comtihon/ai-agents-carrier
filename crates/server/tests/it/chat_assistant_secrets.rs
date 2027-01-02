//! What a session with the assistant shows and stores has no secrets in it.

use carrier_core::{json, Value};

use crate::chat::{calls, text};
use crate::chat_world::{next_draft, until, World, SESSIONS};

/// Has the format of a real one. Put together here, so that secret scanners do
/// not take it for one.
fn token() -> String {
    format!("ghp_{}", "a1".repeat(18))
}

#[tokio::test]
async fn questions_and_their_answers_are_masked() {
    let (world, token) = (World::new(), token());
    let process = world.start().await;
    let session = process.session("ann").await;
    let asks = json!({ "questions": [format!("Is {token} the old one?"), "Which is the new one?"] });
    world.script.next(vec![calls("", &[("ask_user", asks)]), text("Fine.")]);
    process.send("ann", &session, "m1", "Change the token").await;
    process.reaches("ann", &session, "needs_you").await;
    let question = process.entries("ann", &session).await.pop().unwrap();
    assert_eq!(question["questions"][0]["question"], "Is [REDACTED] the old one?");

    let path = format!("{session}/answers");
    let answer = |op: &str| json!({ "op_id": op, "entry": question["id"], "answers": ["yes", format!("{token}!")] });
    let first = process.call("ann", "POST", &path, answer("a1"), 200).await;
    assert_eq!(first["answers"], json!(["yes", "[REDACTED]!"]));
    until("an answer", async || process.told("ann", &session).await.last().unwrap() == "agent Fine.").await;
    // Sent again by a client that never heard of the first one.
    for op in ["a1", "a2"] {
        assert_eq!(process.call("ann", "POST", &path, answer(op), 200).await["answers"], first["answers"]);
    }
    let heard = "Q: Is [REDACTED] the old one?\nA: yes\nQ: Which is the new one?\nA: [REDACTED]!";
    assert_eq!(world.script.results(), [heard]);
    assert!(!json!(process.entries("ann", &session).await).to_string().contains(&token));
    process.stop().await;
}

#[tokio::test]
async fn titles_and_goals_are_masked() {
    let (world, token) = (World::new(), token());
    let process = world.start().await;
    let new = json!({ "op_id": "new", "title": format!("Use {token}"), "goal": format!("Replace {token}") });
    let made = process.call("ann", "POST", SESSIONS, new, 201).await;
    assert_eq!(
        (&made["session"]["title"], &made["plan"]["goal"]),
        (&json!("Use [REDACTED]"), &json!("Replace [REDACTED]"))
    );
    let session = format!("{SESSIONS}/{}", made["session"]["id"].as_str().unwrap());
    let renamed = process.call("ann", "PATCH", &session, json!({ "title": format!("Not {token}") }), 200).await;
    assert_eq!(renamed["title"], "Not [REDACTED]");
    assert!(!process.get("ann", &session).await.to_string().contains(&token));
    process.stop().await;
}

/// The tool gets what the model wrote, and the model finds it in the
/// conversation again.
#[tokio::test]
async fn the_arguments_of_a_call_are_masked_where_they_are_shown() {
    let (world, token) = (World::quick(), token());
    let process = world.start().await;
    let session = process.session("ann").await;
    let arguments = json!({
        "script": format!("curl -H 'X-Key: {token}' https://m.example/x\nmake"),
        "headers": ["Accept: text/plain", "Authorization: Bearer unit-test-bearer"],
        "body": json!({ "user": "ann", "password": "unit-test-password" }).to_string(),
        "nested": { "access_token": "unit-test-field", token.clone(): 1 },
        "auth_json": json!({ "type": "header", "value": "unit-test-value" }).to_string(),
    });
    world.script.next(vec![calls("", &[("deploy", arguments.clone())]), text("Done.")]);
    process.send("ann", &session, "m1", "Deploy").await;
    until("an answer", async || process.told("ann", &session).await.last().unwrap() == "agent Done.").await;

    let call = process.entries("ann", &session).await.remove(1);
    let input: Value = serde_json::from_str(call["input"].as_str().unwrap()).unwrap();
    assert_eq!(input["script"], "curl -H 'X-Key: [REDACTED]' https://m.example/x\nmake");
    assert_eq!(input["headers"][0], "Accept: text/plain");
    assert!(input["body"].as_str().unwrap().contains("ann"), "{input}");
    for secret in [token.as_str(), "unit-test-"] {
        assert!(!call.to_string().contains(secret), "{secret}: {call}");
    }
    assert_eq!(json!(world.slow.calls()), json!([arguments]));
    let messages = world.script.last().messages;
    let asked = messages.iter().find(|message| !message.tool_calls.is_empty()).unwrap();
    assert_eq!(asked.tool_calls[0].arguments, arguments);
    process.stop().await;
}

#[tokio::test]
async fn the_name_and_the_failure_of_a_call_are_masked() {
    let (world, token) = (World::quick(), token());
    let process = world.start().await;
    let session = process.session("ann").await;
    let name = format!("deploy-{token}");
    world.script.next(vec![calls("", &[(&name, json!({ "panics": format!("no {token}") }))]), text("Sorry.")]);
    process.send("ann", &session, "m1", "Deploy").await;
    until("an answer", async || process.told("ann", &session).await.last().unwrap() == "agent Sorry.").await;
    let call = process.entries("ann", &session).await.remove(1);
    assert_eq!((&call["title"], &call["status"]), (&json!("deploy-[REDACTED]"), &json!("failed")));
    assert!(call["output"].as_str().unwrap().contains("panicked"), "{call}");
    assert!(!call.to_string().contains(&token), "{call}");
    assert!(!world.script.results()[0].contains(&token));
    process.stop().await;
}

/// The draft itself stays as it is: it is what gets published.
#[tokio::test]
async fn a_draft_is_told_masked() {
    let (world, token) = (World::new(), token());
    let process = world.start().await;
    let session = process.session("ann").await;
    let mut events = process.events("ann", &session).await;
    let steps = json!([{ "id": "a", "type": "human_approval", "message": format!("Use {token}?") }]).to_string();
    // The message is cut within the token.
    let message = format!("{}{token}", "Begin ".repeat(32));
    let create =
        json!({ "workflow_id": "new", "name": "New", "description": "", "steps_json": steps, "message": message });
    world.script.next(vec![calls("", &[("create_workflow", create)]), text("Look at it.")]);
    process.send("ann", &session, "m1", "Draft one").await;
    let draft = next_draft(&mut events).await;
    assert_eq!(draft["definition"]["steps"][0]["message"], "Use [REDACTED]?");
    assert!(draft["message"].as_str().unwrap().starts_with("Begin ") && !draft.to_string().contains("ghp_"), "{draft}");
    process.reaches("ann", &session, "idle").await;
    assert!(!json!(process.entries("ann", &session).await).to_string().contains("ghp_"));
    let kept = process.get("ann", "/api/v1/drafts/workflows/new").await;
    assert_eq!(kept["definition"]["steps"][0]["message"], format!("Use {token}?"));
    process.stop().await;
}
