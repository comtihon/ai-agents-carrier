use super::*;

/// An agent with these `agentCapabilities`, which refuses to continue a
/// session in a way it does not offer.
fn able(capabilities: Value, turns: Vec<Vec<Value>>) -> Fake {
    let mut fake = fake(turns);
    let others = Arc::clone(&fake.script);
    let loads = capabilities["loadSession"] == true;
    let resumes = capabilities["sessionCapabilities"]["resume"].is_object();
    fake.script = Arc::new(move |method, params| match method {
        "initialize" => vec![json!({ "result": { "agentCapabilities": capabilities } })],
        "session/resume" if resumes => vec![json!({ "result": {} })],
        "session/load" if loads => others(method, params),
        "session/load" | "session/resume" => vec![json!({ "error": { "code": -32601, "message": "no such method" } })],
        _ => others(method, params),
    });
    fake
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_session_is_continued_the_way_the_agent_offers() {
    let cases = [
        (json!({"sessionCapabilities": {"resume": {}}}), "session/resume"),
        (json!({"loadSession": false, "sessionCapabilities": {"resume": {}}}), "session/resume"),
        (json!({"loadSession": true, "sessionCapabilities": {"resume": {}}}), "session/load"),
        (json!({"loadSession": true}), "session/load"),
        (json!({"sessionCapabilities": {"resume": null, "list": {}}}), "session/new"),
        (json!({}), "session/new"),
    ];
    for (capabilities, expected) in cases {
        let fake = able(capabilities.clone(), vec![vec![says("done"), ended()]]);
        let trial = trial().await;
        trial.working().await;
        // Without a replay, too, the answer is that of the new turn.
        assert_eq!(trial.output(&fake).await["result"], "done", "{capabilities}");
        let methods = fake.methods();
        assert_eq!(
            methods,
            ["_proxy/launch", "initialize", expected, "session/prompt", "_proxy/shutdown"],
            "{capabilities}"
        );
        let prompt = &fake.prompts()[0];
        if expected == "session/new" {
            assert!(prompt.starts_with("do it") && prompt.contains("## Resumed after"), "{capabilities}: {prompt}");
            continue;
        }
        assert!(prompt.starts_with("You were interrupted before you finished."), "{capabilities}: {prompt}");
        let heard = fake.heard.lock().unwrap().clone();
        let params = &heard.iter().find(|m| m["method"] == expected).unwrap()["params"];
        assert_eq!((&params["sessionId"], &params["cwd"]), (&json!("s0"), &json!("/workspace")));
        assert!(params["mcpServers"].is_array() && params["_meta"]["carrier"]["run_id"] == "r", "{params}");
        assert!(heard.iter().any(|m| m["method"] == "session/prompt" && m["params"]["sessionId"] == "s0"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_resume_gives_a_new_session_with_the_task() {
    let mut fake = able(json!({"sessionCapabilities": {"resume": {}}}), vec![vec![says("done"), ended()]]);
    let others = Arc::clone(&fake.script);
    fake.script = Arc::new(move |method, params| match method {
        "session/resume" => vec![json!({ "error": { "code": -32002, "message": "unknown session" } })],
        _ => others(method, params),
    });
    let trial = trial().await;
    trial.working().await;
    assert_eq!(trial.output(&fake).await["result"], "done");
    assert_eq!(fake.methods()[2..], ["session/resume", "session/new", "session/prompt", "_proxy/shutdown"]);
    assert!(fake.prompts()[0].starts_with("do it"));
}

/// While an overloaded provider is waited for, the connection goes too.
#[tokio::test(start_paused = true)]
async fn a_connection_lost_in_a_pause_is_replaced_in_the_same_session() {
    let turns = || {
        let busy = json!({ "error": { "code": 1, "message": "HTTP 429 Too Many Requests" } });
        vec![vec![says("half"), busy, json!(HANGS_UP)], vec![says("whole"), ended()]]
    };
    let resuming = able(json!({"sessionCapabilities": {"resume": {}}}), turns());
    assert_eq!(trial().await.output(&resuming).await["result"], "whole");
    let again = ["_proxy/launch", "initialize", "session/resume", "session/prompt", "_proxy/shutdown"];
    assert_eq!(resuming.methods()[4..], again);

    let error = trial().await.run(&able(json!({}), turns())).await.err().unwrap().to_string();
    assert!(error.contains("neither loadSession nor sessionCapabilities.resume"), "{error}");
}
