use super::*;

const ROLE: &str = "You review.";
const CLAUDE: &str = "@agentclientprotocol/claude-agent-acp";
const CODEX: &str = "@agentclientprotocol/codex-acp";

/// An agent that calls itself `name`.
fn named(name: Option<&'static str>, turns: Vec<Vec<Value>>) -> Fake {
    let mut fake = fake(turns);
    let others = Arc::clone(&fake.script);
    fake.script = Arc::new(move |method, params| match method {
        "initialize" => {
            let info = name.map(|name| json!({ "name": name, "version": "1" }));
            vec![json!({ "result": { "agentInfo": info, "agentCapabilities": { "loadSession": true } } })]
        }
        _ => others(method, params),
    });
    fake
}

async fn with_role(agent_input: Value, checkpoint: Option<Value>) -> Trial {
    let mut trial = trial_with(json!({ "agent_input": agent_input }), &[], checkpoint).await;
    trial.job.options.setup.system_prompt = ROLE.into();
    trial
}

/// `_meta.systemPrompt.append` and `_meta.carrier.system_prompt` of `method`.
fn slots(fake: &Fake, method: &str) -> [Value; 2] {
    let heard = fake.heard.lock().unwrap();
    let meta = &heard.iter().find(|m| m["method"] == method).unwrap()["params"]["_meta"];
    [meta["systemPrompt"]["append"].clone(), meta["carrier"]["system_prompt"].clone()]
}

#[tokio::test(start_paused = true)]
async fn every_agent_gets_its_role_once() {
    let cases = [
        (Some(CLAUDE), json!({}), false),
        (Some("pi-carrier-agent"), json!({}), false),
        (Some(CODEX), json!({}), true),
        (Some("deepseek-harness-acp"), json!({}), true),
        (None, json!({}), true),
        (Some(CLAUDE), json!({"system_prompt_in_prompt": true}), true),
        (Some(CODEX), json!({"system_prompt_in_prompt": true}), true),
        (Some(CODEX), json!({"system_prompt_in_prompt": false}), false),
        (Some(CODEX), json!({"system_prompt_in_prompt": null}), true),
    ];
    for (name, agent_input, in_prompt) in cases {
        let fake = named(name, vec![vec![says("ok"), ended()]]);
        with_role(agent_input.clone(), None).await.output(&fake).await;
        let case = format!("{name:?} {agent_input}");
        if in_prompt {
            assert_eq!(fake.prompts(), ["## Your instructions\nYou review.\n\n## Your task\ndo it"], "{case}");
            assert_eq!(slots(&fake, "session/new"), [Value::Null, Value::Null], "{case}");
        } else {
            assert_eq!(fake.prompts(), ["do it"], "{case}");
            assert_eq!(slots(&fake, "session/new"), [ROLE, ROLE], "{case}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_without_a_role_gets_only_its_task() {
    let fake = named(Some(CODEX), vec![vec![says("ok"), ended()]]);
    trial().await.output(&fake).await;
    assert_eq!(fake.prompts(), ["do it"]);
}

/// The process behind a reloaded session is a new one: what it reads from
/// `_meta` it is told again. What was in a prompt is in the history.
#[tokio::test(start_paused = true)]
async fn a_continued_session_is_not_told_its_role_in_a_prompt_again() {
    for (name, slot) in [(CODEX, Value::Null), (CLAUDE, json!(ROLE))] {
        let checkpoint = json!({ "agent_id": "a", "session_id": "s9", "cwd": "/workspace" });
        let fake = named(Some(name), vec![vec![says("one"), ended()], vec![says("two"), ended()]]);
        let trial = with_role(json!({}), Some(checkpoint)).await;
        trial.bench.desk.inbox.send("r", "also this", false);
        trial.output(&fake).await;
        let prompts = fake.prompts();
        assert!(prompts.len() == 2 && prompts.iter().all(|p| !p.contains(ROLE)), "{name}: {prompts:?}");
        assert_eq!(slots(&fake, "session/load"), [slot.clone(), slot], "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_session_that_takes_over_the_work_gets_the_role() {
    let checkpoint = json!({ "agent_id": "a", "session_id": "s9", "cwd": "/workspace" });
    let mut fake = named(Some(CODEX), vec![vec![says("ok"), ended()]]);
    let others = Arc::clone(&fake.script);
    fake.script = Arc::new(move |method, params| match method {
        "session/load" => vec![json!({ "error": { "code": 1, "message": "unknown session" } })],
        _ => others(method, params),
    });
    with_role(json!({}), Some(checkpoint)).await.output(&fake).await;
    let prompts = fake.prompts();
    assert!(prompts.len() == 1 && prompts[0].starts_with("## Your instructions\nYou review."), "{prompts:?}");
}
