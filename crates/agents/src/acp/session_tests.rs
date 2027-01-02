use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::ports::AgentTask;
use futures::{SinkExt, StreamExt};

use super::*;
use crate::acp::granted::MachineAccess;
use crate::acp::transport::{pipe, Dial, DialError, Frame, Opened, Resumption};
use crate::model::AgentTaskRecord;
use crate::ports::Binding;
use crate::runtimes::LaunchOptions;
use crate::testing::{agent_with, Bench};

#[path = "session/resume_tests.rs"]
mod resume_tests;
#[path = "session/role_tests.rs"]
mod role_tests;
#[path = "session/talk_tests.rs"]
mod talk_tests;

/// Instead of a message: the connection is gone.
const HANGS_UP: &str = "hangs up";

/// Answers a request with messages; one without an id is its answer.
type Script = Arc<dyn Fn(&str, &Value) -> Vec<Value> + Send + Sync>;

/// An agent behind a proxy, in memory.
#[derive(Clone)]
struct Fake {
    script: Script,
    heard: Arc<Mutex<Vec<Value>>>,
    dialled: Arc<Mutex<Vec<Option<Resumption>>>>,
    stopped: Arc<Mutex<u32>>,
    /// What a resumed connection replays; `None` = it is gone.
    replay: Option<Vec<Value>>,
}

#[async_trait]
impl Dial for Fake {
    async fn dial(&self, resume: Option<&Resumption>) -> Result<Opened, DialError> {
        self.dialled.lock().unwrap().push(resume.cloned());
        let (ours, mut agent) = pipe();
        if resume.is_some() {
            let replay = self.replay.as_ref().ok_or_else(|| DialError::Lost("unknown connection".into()))?;
            for message in replay {
                agent.send(Frame::Text(message.to_string())).await.unwrap();
            }
        }
        let fake = self.clone();
        tokio::spawn(async move {
            while let Some(frame) = agent.next().await {
                let Frame::Text(text) = frame else { continue };
                let request: Value = serde_json::from_str(&text).unwrap();
                fake.heard.lock().unwrap().push(request.clone());
                let Some(method) = request["method"].as_str() else { continue };
                for mut message in (fake.script)(method, &request["params"]) {
                    if message == HANGS_UP {
                        return;
                    }
                    if message.get("method").is_none() {
                        message["id"] = request["id"].clone();
                    }
                    if agent.send(Frame::Text(message.to_string())).await.is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Opened { connection_id: Some("c1".into()), socket: ours })
    }
}

#[async_trait]
impl Site for Fake {
    async fn start(&self, _: &Assignment) -> Result<Address> {
        Ok(Address { agent_url: Some("http://pod".into()), token: Some("t".into()) })
    }
    async fn find(&self, _: &Assignment, agent_url: Option<String>) -> Option<Address> {
        Some(Address { agent_url, token: Some("t".into()) })
    }
    fn dial(&self, address: &Address) -> Result<Arc<dyn Dial>> {
        assert_eq!((address.agent_url.as_deref(), address.token.as_deref()), (Some("http://pod"), Some("t")));
        Ok(Arc::new(self.clone()))
    }
    fn audience(&self, _: &Assignment) -> (Binding, String) {
        (Binding::Bearer, "http://carrier".into())
    }
    async fn stop(&self, _: &Assignment) {
        *self.stopped.lock().unwrap() += 1;
    }
}

fn says(text: &str) -> Value {
    let content = json!({ "type": "text", "text": text });
    json!({ "method": "session/update", "params": { "update": { "sessionUpdate": "agent_message_chunk", "content": content } } })
}

fn ended() -> Value {
    json!({ "result": { "stopReason": "end_turn", "usage": { "inputTokens": 5, "outputTokens": 7 } } })
}

/// An agent that answers its prompts with `turns`, one after the other.
fn fake(turns: impl IntoIterator<Item = Vec<Value>>) -> Fake {
    let turns = Mutex::new(turns.into_iter().collect::<std::collections::VecDeque<_>>());
    let script = move |method: &str, _: &Value| match method {
        "initialize" => vec![json!({ "result": { "agentCapabilities": { "loadSession": true } } })],
        "session/new" => vec![json!({ "result": { "sessionId": "s1" } })],
        "session/load" => vec![says("history"), json!({ "result": {} })],
        "session/prompt" => turns.lock().unwrap().pop_front().unwrap_or_default(),
        "session/cancel" => Vec::new(),
        _ => vec![json!({ "result": {} })],
    };
    Fake {
        script: Arc::new(script),
        heard: Arc::default(),
        dialled: Arc::default(),
        stopped: Arc::default(),
        replay: None,
    }
}

impl Fake {
    fn methods(&self) -> Vec<String> {
        let heard = self.heard.lock().unwrap();
        heard.iter().filter_map(|m| m["method"].as_str().map(str::to_owned)).collect()
    }

    fn prompts(&self) -> Vec<String> {
        let heard = self.heard.lock().unwrap();
        let prompts = heard.iter().filter(|m| m["method"] == "session/prompt");
        prompts.map(|m| m["params"]["prompt"][0]["text"].as_str().unwrap().to_owned()).collect()
    }
}

struct Trial {
    bench: Bench,
    job: Assignment,
}

async fn trial_with(fields: Value, expected: &[&str], checkpoint: Option<Value>) -> Trial {
    let bench = Bench::new().await;
    let record = AgentTaskRecord { id: "t1".into(), run_id: "r".into(), step_id: "s".into(), ..Default::default() };
    bench.desk.tasks.insert(&record).await.unwrap();
    let options = LaunchOptions {
        task_id: "t1".into(),
        expected: expected.iter().map(|f| (*f).to_owned()).collect(),
        ..LaunchOptions::default()
    };
    let task = AgentTask {
        run_id: "r".into(),
        step_id: "s".into(),
        agent: agent_with("a", fields),
        prompt: "do it".into(),
        system_prompt: String::new(),
        mcp_servers: Vec::new(),
        env: Vec::new(),
        resume_from: checkpoint,
        options: options.into_options(),
    };
    let job = bench.desk.assignment(task).unwrap();
    Trial { bench, job }
}

async fn trial() -> Trial {
    trial_with(json!({}), &[], None).await
}

impl Trial {
    async fn run(&self, fake: &Fake) -> Result<Launched> {
        run(&self.bench.desk, &self.job, fake).await
    }

    async fn output(&self, fake: &Fake) -> Object {
        match self.run(fake).await.unwrap() {
            Launched::Finished(output) => output.fields,
            _ => panic!("not finished"),
        }
    }

    async fn record(&self) -> AgentTaskRecord {
        self.bench.desk.tasks.get("t1").await.unwrap().unwrap()
    }

    async fn working(&self) {
        let session = AgentSession {
            agent_url: Some("http://pod".into()),
            connection_id: Some("c0".into()),
            session_id: "s0".into(),
            prompt_id: Some(3),
            next_id: 4,
            cwd: Some("/workspace".into()),
            ..AgentSession::default()
        };
        let mut record = self.record().await;
        record.acp = Some(session);
        self.bench.desk.tasks.put(&record).await.unwrap();
    }
}

/// The model of the definition reaches Claude Code; what names one more closely wins.
#[tokio::test(start_paused = true)]
async fn the_model_of_the_agent() {
    let cases = [
        (json!({"model": "opus-a"}), json!({"options": {"model": "opus-a"}})),
        (
            json!({"model": "opus-a", "claude_code_options": {"maxTurns": 3}}),
            json!({"options": {"model": "opus-a", "maxTurns": 3}}),
        ),
        (
            json!({"model": "opus-a", "claude_code_options": {"model": "sonnet-b"}}),
            json!({"options": {"model": "sonnet-b"}}),
        ),
        (json!({"model": "opus-a", "acp_config_options": {"model": "sonnet-b"}}), Value::Null),
        (json!({"model": ""}), Value::Null),
        (json!({}), Value::Null),
    ];
    for (agent_input, expected) in cases {
        let fake = fake([vec![says("ok"), ended()]]);
        let mut trial = trial_with(json!({ "agent_input": agent_input }), &[], None).await;
        trial.bench.desk.machine_access = MachineAccess::new(["a".to_owned()]);
        trial.output(&fake).await;
        let heard = fake.heard.lock().unwrap().clone();
        let new = heard.iter().find(|m| m["method"] == "session/new").unwrap();
        assert_eq!(new["params"]["_meta"]["claudeCode"], expected, "{agent_input}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_is_held_to_the_grants_of_the_agent() {
    let input = json!({"claude_code_options": {"settingSources": ["user"], "disallowedTools": ["Write"]}});
    let mut trial = trial_with(json!({ "agent_input": input }), &[], None).await;
    trial.job.options.setup.blocked_commands = vec!["gh".into()];
    let fake = fake([vec![says("ok"), ended()]]);
    trial.output(&fake).await;
    let heard = fake.heard.lock().unwrap().clone();
    let new = heard.iter().find(|m| m["method"] == "session/new").unwrap();
    let expected = json!({"strictMcpConfig": true, "settingSources": [], "disallowedTools": ["Write", "Bash(gh:*)"]});
    assert_eq!(new["params"]["_meta"]["claudeCode"]["options"], expected);
}

/// An agent that calls itself `name`, offers `models` and refuses any other.
fn choosy(name: &'static str, models: &'static [&'static str]) -> Fake {
    let mut fake = fake([vec![says("ok"), ended()]]);
    let others = Arc::clone(&fake.script);
    fake.script = Arc::new(move |method, params| match method {
        "initialize" => vec![json!({ "result": { "agentInfo": { "name": name } } })],
        "session/new" => {
            let options: Vec<_> = models.iter().map(|m| json!({ "value": m, "name": m })).collect();
            let option = json!({ "id": "llm", "category": "model", "currentValue": models[0], "options": options });
            vec![json!({ "result": { "sessionId": "s1", "configOptions": [option] } })]
        }
        "session/set_config_option" if !models.iter().any(|m| params["value"] == *m) => {
            vec![json!({ "error": { "code": -32602, "message": "no such model" } })]
        }
        _ => others(method, params),
    });
    fake
}

/// Every kind of agent is told its model, each the way it understands.
#[tokio::test(start_paused = true)]
async fn the_model_as_a_session_option() {
    const MODELS: &[&str] = &["gpt-a", "gpt-b"];
    let set = |value: &str| vec![json!({ "sessionId": "s1", "configId": "llm", "value": value })];
    let cases = [
        ("codex", json!({"model": "gpt-b"}), set("gpt-b")),
        // It has this one already.
        ("codex", json!({"model": "gpt-a"}), Vec::new()),
        ("codex", json!({}), Vec::new()),
        // Claude Code was told when the session was opened.
        ("claude-agent-acp", json!({"model": "opus-a"}), Vec::new()),
        ("claude-agent-acp", json!({"model": "gpt-b"}), set("gpt-b")),
    ];
    for (name, agent_input, expected) in cases {
        let fake = choosy(name, MODELS);
        trial_with(json!({ "agent_input": agent_input }), &[], None).await.output(&fake).await;
        let heard = fake.heard.lock().unwrap().clone();
        let told: Vec<_> =
            heard.iter().filter(|m| m["method"] == "session/set_config_option").map(|m| m["params"].clone()).collect();
        assert_eq!(told, expected, "{name} {agent_input}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_without_its_model_does_not_work_unless_it_is_one_of_a_pool() {
    let wrong = json!({ "agent_input": {"model": "opus-a"} });
    let error = trial_with(wrong, &[], None).await.run(&choosy("codex", &["gpt-a"])).await.err().unwrap().to_string();
    assert!(error.contains("refused the model 'opus-a' (agent_input.model)"), "{error}");

    let pooled = json!({ "agent_input": {"model": "opus-a"}, "pool_id": "p" });
    assert_eq!(trial_with(pooled, &[], None).await.output(&choosy("codex", &["gpt-a"])).await["result"], "ok");
}

#[tokio::test(start_paused = true)]
async fn a_task_from_launch_to_output() {
    let ask = json!({ "id": 90, "method": "session/request_permission", "params": {
        "toolCall": { "title": "ls" }, "options": [{ "optionId": "yes", "kind": "allow_once" }],
    } });
    let fake = fake([vec![says("Hel"), ask, says("lo"), ended()]]);
    let trial = trial_with(
        json!({"agent_input": {"acp_session_mode": "yolo", "acp_config_options": {"effort": "high"}}}),
        &[],
        None,
    )
    .await;
    let output = trial.output(&fake).await;
    assert_eq!(output["result"], "Hello");
    assert_eq!(
        (&output["token_usage"]["input_tokens"], &output["token_usage"]["output_tokens"]),
        (&json!(5), &json!(7))
    );
    assert_eq!(
        fake.methods(),
        [
            "_proxy/launch",
            "initialize",
            "session/new",
            "session/set_mode",
            "session/set_config_option",
            "session/prompt",
            "_proxy/shutdown"
        ]
    );
    assert_eq!(fake.prompts(), ["do it"]);
    let heard = fake.heard.lock().unwrap().clone();
    let new = heard.iter().find(|m| m["method"] == "session/new").unwrap();
    assert_eq!(
        (&new["params"]["cwd"], &new["params"]["_meta"]["carrier"]["run_id"]),
        (&json!("/workspace"), &json!("r"))
    );
    let answer = heard.iter().find(|m| m["id"] == 90).unwrap();
    assert_eq!(answer["result"]["outcome"], json!({ "outcome": "selected", "optionId": "yes" }));
    let record = trial.record().await;
    assert_eq!((record.status, record.acp), (TaskStatus::Finished, None));
    assert_eq!(*fake.stopped.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn pictures_go_with_the_first_prompt_to_an_agent_that_can_look() {
    let mut trial = trial().await;
    let values = Arc::clone(&trial.bench.desk.values);
    let image = images::store(&*values, "image/png", "aGk=".into()).await.unwrap();
    trial.job.options.images = vec![image.clone()];
    let blind = fake([vec![ended()]]);
    let error = trial.run(&blind).await.err().unwrap().to_string();
    assert!(error.contains("cannot look at pictures") && blind.prompts().is_empty(), "{error}");

    let mut seeing = fake([vec![says("a cat"), ended()]]);
    let others = Arc::clone(&seeing.script);
    seeing.script = Arc::new(move |method, params| match method {
        "initialize" => vec![json!({ "result": { "agentCapabilities": { "promptCapabilities": { "image": true } } } })],
        _ => others(method, params),
    });
    assert_eq!(trial.output(&seeing).await["result"], "a cat");
    let heard = seeing.heard.lock().unwrap().clone();
    let prompt = heard.iter().find(|m| m["method"] == "session/prompt").unwrap();
    let picture = json!({ "type": "image", "mimeType": "image/png", "data": "aGk=" });
    assert_eq!(prompt["params"]["prompt"], json!([{ "type": "text", "text": "do it" }, picture]));
}

#[tokio::test(start_paused = true)]
async fn a_running_turn_is_taken_up_after_a_restart() {
    let mut fake = fake([]);
    fake.replay = Some(vec![says("all "), says("of it"), json!({ "id": 3, "result": { "stopReason": "end_turn" } })]);
    let trial = trial().await;
    trial.working().await;
    assert_eq!(trial.output(&fake).await["result"], "all of it");
    assert_eq!(fake.methods(), ["_proxy/shutdown"]);
    let resumed = Resumption { connection_id: "c0".into(), last_seq: 0 };
    assert_eq!(*fake.dialled.lock().unwrap(), [Some(resumed)]);
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_goes_on_in_the_same_session() {
    let fake = fake([vec![says("done"), ended()]]);
    let trial = trial().await;
    trial.working().await;
    // The replayed history is not part of the answer.
    assert_eq!(trial.output(&fake).await["result"], "done");
    assert_eq!(fake.methods(), ["_proxy/launch", "initialize", "session/load", "session/prompt", "_proxy/shutdown"]);
    let heard = fake.heard.lock().unwrap().clone();
    let load = heard.iter().find(|m| m["method"] == "session/load").unwrap();
    assert_eq!((&load["params"]["sessionId"], &load["params"]["cwd"]), (&json!("s0"), &json!("/workspace")));
    assert!(fake.prompts()[0].starts_with("You were interrupted before you finished."));
}

#[tokio::test(start_paused = true)]
async fn a_spent_account_ends_the_attempt_with_a_checkpoint() {
    let spent = json!({ "error": { "code": -32603, "message": "Internal error: You've hit your limit", "data": {"errorKind": "rate_limit"} } });
    let fake = fake([vec![says("half"), spent]]);
    let trial = trial().await;
    let error = trial.run(&fake).await.err().unwrap();
    assert!(matches!(&error, Error::Exhausted(_)), "{error}");
    assert_eq!(trial.record().await.status, TaskStatus::Limited);
    let state = trial.bench.state().await;
    let stored = &state["_quota_checkpoint_s"];
    assert_eq!(
        (&stored["session_id"], &stored["task_key"], &stored["cwd"], &stored["workspace_run_id"]),
        (&json!("s1"), &json!("t1"), &json!("/workspace"), &json!("r"))
    );
    assert_eq!(*fake.stopped.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn after_a_quota_stop_the_session_goes_on_without_its_task_again() {
    let checkpoint =
        json!({ "agent_id": "a", "session_id": "s9", "cwd": "/workspace", "limited_at": "2026-05-01T10:00:00Z" });
    let trial = trial_with(json!({}), &[], Some(checkpoint)).await;
    let fake = fake([vec![says("done"), ended()]]);
    assert_eq!(trial.output(&fake).await["result"], "done");
    let methods = fake.methods();
    assert!(methods.contains(&"session/load".into()) && !methods.contains(&"session/new".into()), "{methods:?}");
    let prompts = fake.prompts();
    assert!(prompts.len() == 1 && !prompts[0].contains("do it"), "{prompts:?}");
}

#[tokio::test(start_paused = true)]
async fn what_an_attempt_used_is_known_however_it_ends() {
    let used =
        json!({ "_meta": { "carrier": { "usage": { "input_tokens": 1, "output_tokens": 2, "total_tokens": 3 } } } });
    let message = "You've hit your limit";
    let spent = json!({ "error": { "code": -32603, "message": message, "data": used } });
    let trial = trial().await;
    trial.bench.desk.inbox.send("r", "also this", false);
    assert!(trial.run(&fake([vec![says("x"), ended()], vec![spent]])).await.is_err());
    let told = json!({ "input_tokens": 6, "output_tokens": 9, "total_tokens": 15 });
    assert_eq!(trial.bench.state().await["_live_token_usage_s"], told);

    // A turn that does not say what it used is not taken for one without cost.
    let silent = json!({ "error": { "code": -32603, "message": message } });
    let trial = trial_with(json!({}), &[], None).await;
    trial.bench.desk.inbox.send("r", "also this", false);
    assert!(trial.run(&fake([vec![says("x"), ended()], vec![silent]])).await.is_err());
    assert_eq!(trial.bench.state().await["_live_token_usage_s"]["incomplete"], true);
}

#[tokio::test(start_paused = true)]
async fn an_overloaded_provider_is_waited_for_in_the_session() {
    let busy = json!({ "error": { "code": 1, "message": "HTTP 429 Too Many Requests" } });
    let fake = fake([vec![says("half"), busy], vec![says("whole"), ended()]]);
    let trial = trial().await;
    let before = tokio::time::Instant::now();
    assert_eq!(trial.output(&fake).await["result"], "whole");
    assert!(before.elapsed() >= Duration::from_secs(60));
    assert_eq!(fake.methods().iter().filter(|m| *m == "session/new").count(), 1);
    assert_eq!(fake.prompts().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn other_errors_fail_the_step() {
    let fake = fake([vec![json!({ "error": { "code": 1, "message": "model stream dropped" } })]]);
    let trial = trial().await;
    let error = trial.run(&fake).await.err().unwrap();
    assert_eq!(error.to_string(), "[step 's'] agent 'a': model stream dropped");
    assert_eq!(trial.record().await.status, TaskStatus::Failed);
}

#[tokio::test(start_paused = true)]
async fn a_question_ends_the_attempt_and_its_answer_goes_into_the_session() {
    let ask = json!({ "id": 91, "method": "_carrier/ask", "params": { "question": "Which?", "options": ["a", "b"] } });
    let first = fake([vec![ask, json!({ "result": { "stopReason": "cancelled" } })]]);
    let trial = trial().await;
    let Launched::Question { questions, resume_from } = trial.run(&first).await.unwrap() else { panic!() };
    assert_eq!(questions, ["Which?\nOptions: a, b"]);
    assert_eq!(resume_from["session_id"], "s1");
    assert_eq!(trial.record().await.status, TaskStatus::Limited);

    let second = fake([vec![says("a it is"), ended()]]);
    let trial = trial_with(json!({}), &[], Some(resume_from)).await;
    assert_eq!(trial.output(&second).await["result"], "a it is");
    assert_eq!(second.methods()[2..], ["session/load", "session/prompt", "_proxy/shutdown"]);
    assert!(second.prompts()[0].starts_with("The answers to your questions:"));
}

#[tokio::test(start_paused = true)]
async fn an_answer_without_the_expected_fields_is_asked_for_once() {
    let fake = fake([vec![says("I did it"), ended()], vec![says("```json\n{\"pr\": 5}\n```"), ended()]]);
    let trial = trial_with(json!({}), &["pr"], None).await;
    let output = trial.output(&fake).await;
    assert!(output["result"].as_str().unwrap().contains("\"pr\": 5"));
    assert_eq!(fake.prompts().len(), 2);
    assert_eq!(output["token_usage"]["output_tokens"], 14);
}

#[tokio::test(start_paused = true)]
async fn messages_become_further_turns() {
    let fake = fake([vec![says("one"), ended()], vec![says("two"), ended()]]);
    let trial = trial().await;
    trial.bench.desk.inbox.send("r", "also do this", false);
    assert!(trial.output(&fake).await["result"].as_str().unwrap().contains("two"));
    assert!(fake.prompts()[1].contains("also do this"));
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_refuses_its_mode_does_not_work() {
    let mut fake = fake([vec![says("x"), ended()]]);
    let usual = Arc::clone(&fake.script);
    fake.script = Arc::new(move |method, params| match method {
        "session/set_mode" => vec![json!({ "error": { "code": 1, "message": "no such mode" } })],
        _ => usual(method, params),
    });
    let trial = trial_with(json!({"agent_input": {"acp_session_mode": "plan"}}), &[], None).await;
    let error = trial.run(&fake).await.err().unwrap().to_string();
    assert!(error.contains("could not be put in mode 'plan' (agent_input.acp_session_mode): no such mode"), "{error}");
    assert!(fake.prompts().is_empty());
}
