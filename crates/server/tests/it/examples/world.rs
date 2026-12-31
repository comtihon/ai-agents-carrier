use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;
use carrier_agents::runtimes::Runtimes;
use carrier_agents::step::AgentStep;
use carrier_auth::access::Catalog;
use carrier_core::model::{Caller, Run, RunStatus, RuntimeKind, StepStatus};
use carrier_core::ports::{AgentOutput, AgentRuntime, AgentTask, Launched, StartRun};
use carrier_core::{json, Error, Result, Value};
use carrier_net::{jws, HttpClient};
use carrier_server::app::{Base, Extensions, Foundation, Plugin, Services};
use carrier_server::plugins::agents::AgentsPlugin;
use carrier_server::plugins::integrations::IntegrationsPlugin;
use carrier_server::plugins::Links;
use carrier_store::Store;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

use crate::support::Api;

pub const APPROVALS: &str = "C0UNITAPPROVALS";
pub const GITHUB_TOKEN: &str = "sk-unit-test-github";
pub const SLACK_TOKEN: &str = "sk-unit-test-slack";
pub const SLACK: &str = "POST slack.com/api/chat.postMessage";
const LLM: &str = "POST llm.example.com/v1/chat/completions";
const MCP: &str = "POST mcp.example.com/mcp";
const SECRET: &str = "sk-unit-test-hook";
/// What a deployment sets for the examples.
const SETTINGS: &[(&str, &str)] = &[
    ("BASE_URL", "https://carrier.test"),
    ("WEBHOOK_SECRET", SECRET),
    ("GITHUB_READ_TOKEN", GITHUB_TOKEN),
    ("SECRET_HOST_BINDINGS", r#"{"GITHUB_READ_TOKEN": ["api.github.com"]}"#),
    ("SLACK_BOT_TOKEN", SLACK_TOKEN),
    ("SLACK_APPROVALS_CHANNEL", APPROVALS),
    ("SENTRY_ORG", "acme"),
    ("SENTRY_AUTH_TOKEN", "sk-unit-test-sentry"),
    ("SENTRY_CLIENT_SECRET", SECRET),
    ("LLM_INTEGRATIONS", r#"[{"name": "models", "base_url": "https://llm.example.com/v1", "default_model": "m"}]"#),
    ("MODELS_API_KEY", "sk-unit-test-llm"),
    ("LLM_PROVIDER", "models"),
    ("META_LLM_PROVIDER", "models"),
    ("MCP_INTEGRATIONS", r#"[{"name": "jira", "url": "https://mcp.example.com/mcp", "auth": "none"}]"#),
    ("MCP_DATASOURCES_ENABLED", "false"),
];

/// Name, text and content of every file in this directory of `examples/`.
pub fn files(directory: &str) -> Vec<(String, String, Value)> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples").join(directory);
    let mut found: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let content = serde_norway::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            (path.file_stem().unwrap().to_str().unwrap().to_owned(), text, content)
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// The services the examples talk to.
#[derive(Clone, Default)]
struct Outside(Arc<Mutex<Answers>>);

#[derive(Default)]
struct Answers {
    /// Method and address (`GET api.github.com/search`), as far as they matter.
    routes: Vec<(String, u16, Value)>,
    /// Of the model, by a phrase of the prompt.
    model: Vec<(&'static str, &'static str)>,
    /// Of the tools of the MCP server.
    tools: BTreeMap<&'static str, Value>,
    /// Requests nothing answers.
    unexpected: Vec<String>,
}

/// Method and address a request was meant for.
fn meant_for(request: &wiremock::Request) -> String {
    format!("{} {}", request.method, request.url.path().trim_start_matches('/'))
}

fn prompt(request: &wiremock::Request) -> String {
    let body: Value = request.body_json().unwrap();
    let messages = body["messages"].as_array().unwrap().iter();
    messages.map(|message| message["content"].as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

impl Answers {
    fn model(&self, prompt: &str) -> Option<Value> {
        // The model that judges what an agent did is content.
        let judge = ("DECISION: PASS or", "DECISION: PASS\nREASON: done");
        let text = [judge].iter().chain(&self.model).find(|(phrase, _)| prompt.contains(phrase))?.1;
        let choice = json!({ "message": { "role": "assistant", "content": text }, "finish_reason": "stop" });
        Some(json!({ "model": "m", "choices": [choice], "usage": { "prompt_tokens": 1, "completion_tokens": 1 } }))
    }

    fn mcp(&self, message: &Value) -> Option<Value> {
        let result = match message["method"].as_str()? {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"], "capabilities": { "tools": {} },
                "serverInfo": { "name": "jira", "version": "1" },
            }),
            "tools/list" => {
                let tool = |name: &&str| json!({ "name": name, "inputSchema": { "type": "object" } });
                json!({ "tools": self.tools.keys().map(tool).collect::<Vec<_>>() })
            }
            "tools/call" => {
                let answer = self.tools.get(message["params"]["name"].as_str()?)?;
                json!({ "content": [{ "type": "text", "text": answer.to_string() }] })
            }
            _ => return None,
        };
        Some(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }))
    }
}

impl Respond for Outside {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut answers = self.0.lock().unwrap();
        let meant = meant_for(request);
        let answer = match meant.as_str() {
            LLM => answers.model(&prompt(request)).map(|answer| (200, answer)),
            MCP => {
                let message: Value = request.body_json().unwrap();
                if message["id"].is_null() {
                    return ResponseTemplate::new(202);
                }
                answers.mcp(&message).map(|answer| (200, answer))
            }
            SLACK => Some((200, json!({ "ok": true, "ts": "1700000000.000100", "channel": APPROVALS }))),
            _ => {
                let route = answers.routes.iter().find(|(address, _, _)| meant.starts_with(address));
                route.map(|(_, status, body)| (*status, body.clone()))
            }
        };
        let (status, body) = answer.unwrap_or_else(|| {
            answers.unexpected.push(meant);
            (404, json!({ "error": "nothing answers this" }))
        });
        ResponseTemplate::new(status).set_body_json(body)
    }
}

/// Agents that answer at once.
#[derive(Default)]
struct Agents {
    replies: Mutex<BTreeMap<String, Result<Value>>>,
    /// Agent and input of every task.
    tasks: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl AgentRuntime for Agents {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    async fn launch(&self, task: AgentTask, _: CancellationToken) -> Result<Launched> {
        self.tasks.lock().unwrap().push((task.agent.id.clone(), task.options["input"].clone()));
        let reply = self.replies.lock().unwrap().get(&task.agent.id).cloned();
        let reply = reply.unwrap_or_else(|| Err(Error::Internal(format!("{} was not expected", task.agent.id))))?;
        let fields = reply.as_object().unwrap().clone();
        Ok(Launched::Finished(AgentOutput { fields, ..AgentOutput::default() }))
    }

    async fn is_alive(&self, _: &str) -> bool {
        true
    }

    async fn cleanup(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

/// The agents plugin with [`Agents`] instead of its runtimes.
struct WithAgents {
    plugin: AgentsPlugin,
    links: Arc<Links>,
    agents: Arc<Agents>,
}

#[async_trait]
impl Plugin for WithAgents {
    fn catalog(&self, catalog: Catalog, store: &Store) -> Catalog {
        self.plugin.catalog(catalog, store)
    }

    async fn extend(&self, base: &Base) -> Result<Extensions> {
        let extensions = self.plugin.extend(base).await?;
        let mut parts = self.links.agents.get().unwrap().clone();
        parts.executor.agents.runtimes = Runtimes::new(vec![Arc::clone(&self.agents) as _]);
        let step = AgentStep::new(parts.executor, parts.notifier);
        Ok(Extensions { step_types: vec![Arc::new(step)], ..extensions })
    }

    fn connect(&self, services: &Services) -> Result<()> {
        self.plugin.connect(services)
    }
}

/// A carrier in which every example is saved, with the agents they name.
pub struct World {
    pub api: Api,
    server: MockServer,
    outside: Outside,
    agents: Arc<Agents>,
}

impl World {
    pub async fn new() -> Self {
        let (server, outside, agents) = (MockServer::start().await, Outside::default(), Arc::new(Agents::default()));
        Mock::given(any()).respond_with(outside.clone()).mount(&server).await;
        let http = HttpClient::detoured(&server.uri()).unwrap();
        let foundation = Foundation { http: http.clone(), trusted: http, ..Foundation::memory(SETTINGS).unwrap() };
        let links = Arc::new(Links::default());
        let plugin = AgentsPlugin::new(Arc::clone(&links));
        let plugins: Vec<Box<dyn Plugin>> = vec![
            Box::new(IntegrationsPlugin::new(Arc::clone(&links))),
            Box::new(WithAgents { plugin, links, agents: Arc::clone(&agents) }),
        ];
        let world = Self { api: Api::from(foundation, plugins).await, server, outside, agents };
        for (_, _, source) in files("datasources") {
            world.api.post("/api/v1/datasources", source).await.expect(201);
        }
        let workflows = files("workflows");
        let steps = workflows.iter().flat_map(|(_, _, workflow)| workflow["steps"].as_array().unwrap());
        for id in steps.filter_map(|step| step["agent_id"].as_str()).collect::<BTreeSet<_>>() {
            let agent = json!({ "id": id, "name": id, "image": "i", "default_runtime": "docker" });
            world.api.post("/api/v1/agents", agent).await.expect(201);
        }
        for (_, _, workflow) in workflows {
            world.api.post("/api/v1/workflows", workflow).await.expect(201);
        }
        world
    }

    /// Answer requests to addresses that begin like this one.
    pub fn on(&self, address: &str, status: u16, body: Value) {
        self.outside.0.lock().unwrap().routes.push((address.into(), status, body));
    }

    /// What the model says to a prompt with this phrase.
    pub fn says(&self, phrase: &'static str, answer: &'static str) {
        self.outside.0.lock().unwrap().model.push((phrase, answer));
    }

    /// A tool of the MCP server and its answer.
    pub fn tool(&self, name: &'static str, answer: Value) {
        self.outside.0.lock().unwrap().tools.insert(name, answer);
    }

    pub fn agent(&self, id: &str, reply: Result<Value>) {
        self.agents.replies.lock().unwrap().insert(id.into(), reply);
    }

    /// Agent and input of every task that was given out.
    pub fn tasks(&self) -> Vec<(String, Value)> {
        self.agents.tasks.lock().unwrap().clone()
    }

    /// The requests to addresses that begin like this one.
    pub async fn sent(&self, address: &str) -> Vec<wiremock::Request> {
        let mut sent = self.server.received_requests().await.unwrap();
        sent.retain(|request| meant_for(request).starts_with(address));
        sent
    }

    pub async fn bodies(&self, address: &str) -> Vec<Value> {
        self.sent(address).await.iter().map(|request| request.body_json().unwrap()).collect()
    }

    /// Channel and text of every Slack message.
    pub async fn posts(&self) -> Vec<(String, String)> {
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        self.bodies(SLACK).await.iter().map(|body| (text(&body["channel"]), text(&body["text"]))).collect()
    }

    /// What the model was asked, without the judge's questions.
    pub async fn prompts(&self) -> Vec<String> {
        let prompts = self.sent(LLM).await;
        prompts.iter().map(prompt).filter(|prompt| !prompt.contains("DECISION:")).collect()
    }

    /// The arguments of every call of this MCP tool.
    pub async fn arguments(&self, tool: &str) -> Vec<Value> {
        let messages = self.bodies(MCP).await;
        let calls = messages.iter().filter(|m| m["method"] == "tools/call" && m["params"]["name"] == tool);
        calls.map(|call| call["params"]["arguments"].clone()).collect()
    }

    /// Nothing was asked that no test answered.
    #[track_caller]
    pub fn all_expected(&self) {
        let unexpected = &self.outside.0.lock().unwrap().unexpected;
        assert!(unexpected.is_empty(), "{unexpected:?}");
    }

    /// The run a schedule starts at this time.
    pub async fn scheduled(&self, workflow: &str, at: &str) -> Run {
        let info = json!({ "triggered_at": at, "type": "cron", "scheduled_at": at, "step_id": "schedule" });
        let request = StartRun {
            workflow_id: workflow.into(),
            user_request: format!("At {at}"),
            state: json!({ "trigger_info": info }).as_object().unwrap().clone(),
            ..StartRun::default()
        };
        let run = self.api.app.services.runs.start_as(&Caller::System, request).await.unwrap();
        self.settled(&run.id).await
    }

    /// The run a webhook with this body starts.
    pub async fn delivered(&self, workflow: &str, header: &str, body: &Value) -> Run {
        let value = format!("sha256={}", signature(&body.to_string()));
        let started = self.deliver(&format!("webhooks/{workflow}"), &[(header, &value)], body).await;
        self.settled(started["run_id"].as_str().unwrap()).await
    }

    pub async fn deliver(&self, path: &str, headers: &[(&str, &str)], body: &Value) -> Value {
        let request = headers
            .iter()
            .fold(Request::post(format!("/api/v1/{path}")), |request, (name, value)| request.header(*name, *value));
        self.api.send(request.body(Body::from(body.to_string())).unwrap()).await.expect(202)
    }

    /// Answer the approval the run waits for.
    pub async fn decide(&self, run: &Run, decision: &str, body: Value) -> Run {
        assert_eq!(run.status, RunStatus::WaitingApproval);
        let path = format!("/api/v1/workflows/runs/{}/{decision}", run.id);
        let answer = self.api.post(&path, body).await;
        assert!(answer.status.is_success(), "{}", answer.json());
        self.settled(&run.id).await
    }

    /// The run once it has ended or waits for a person, and so has every other.
    pub async fn settled(&self, id: &str) -> Run {
        let settled = async {
            loop {
                self.api.app.services.runs.idle().await;
                let run = self.get(id).await;
                if run.status != RunStatus::Running {
                    return run;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), settled).await.unwrap()
    }

    pub async fn get(&self, id: &str) -> Run {
        self.api.app.services.run_store.get(id).await.unwrap().unwrap()
    }
}

/// Of a body, in hexadecimal digits.
pub fn signature(body: &str) -> String {
    jws::hmac_sha256(SECRET.as_bytes(), body.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The steps that did their work.
pub fn finished(run: &Run) -> BTreeSet<&str> {
    let done = run.step_statuses.iter().filter(|(_, status)| **status == StepStatus::Finished);
    done.map(|(step, _)| step.as_str()).collect()
}

/// The run ended well: `did` was done and `not` was not.
#[track_caller]
pub fn ended(run: &Run, status: RunStatus, did: &[&str], not: &[&str]) {
    let done = finished(run);
    assert_eq!(run.status, status, "{:?} {:?}", run.step_statuses, run.state.get("error"));
    assert!(did.iter().all(|step| done.contains(step)), "{did:?}: {:?}", run.step_statuses);
    assert!(not.iter().all(|step| !done.contains(step)), "{not:?}: {:?}", run.step_statuses);
}
