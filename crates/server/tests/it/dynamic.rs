//! A dynamic step through the HTTP API, as the web UI drives it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::runtimes::Runtimes;
use carrier_core::model::RuntimeKind;
use carrier_core::ports::{
    AgentOutput, AgentRuntime, AgentTask, ChatMessage, ChatRequest, ChatResponse, ChatRole, Launched, Llm, LlmProvider,
    Usage,
};
use carrier_core::{json, Error, Result, Value};
use carrier_dynamic::Pace;
use carrier_server::app::{Base, Extensions, Foundation, Plugin};
use carrier_server::plugins::agents::AgentsPlugin;
use carrier_server::plugins::dynamic::DynamicPlugin;
use carrier_server::plugins::{AgentSupport, Links};
use tokio_util::sync::CancellationToken;

use crate::support::Api;

/// A planner that answers in order.
#[derive(Clone, Default)]
pub struct Script(pub Arc<Mutex<VecDeque<Value>>>);

#[async_trait]
impl Llm for Script {
    async fn chat(&self, _: ChatRequest) -> Result<ChatResponse> {
        let answer = self.0.lock().unwrap().pop_front();
        let answer = answer.ok_or_else(|| Error::Invalid("the planner was asked more than scripted".into()))?;
        let message = ChatMessage::new(ChatRole::Assistant, answer.to_string());
        Ok(ChatResponse { message, usage: Usage::default(), model: "m".into() })
    }
}

impl LlmProvider for Script {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(self.clone()))
    }

    fn names(&self) -> Vec<String> {
        vec!["m".into()]
    }
}

/// Agents that finish at once.
struct Quick;

#[async_trait]
impl AgentRuntime for Quick {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Docker
    }

    async fn launch(&self, task: AgentTask, _: CancellationToken) -> Result<Launched> {
        let summary = format!("{} done", task.step_id);
        let fields = json!({ "summary": summary }).as_object().unwrap().clone();
        Ok(Launched::Finished(AgentOutput { text: summary, fields, ..AgentOutput::default() }))
    }

    async fn is_alive(&self, _: &str) -> bool {
        true
    }

    async fn cleanup(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

/// Hands the parts of the agents plugin on, with agents of its own.
struct WithAgents {
    runtime: Arc<dyn AgentRuntime>,
    from: Arc<Links>,
    to: Arc<Links>,
}

#[async_trait]
impl Plugin for WithAgents {
    async fn extend(&self, _: &Base) -> Result<Extensions> {
        let mut parts = self.from.agents.get().unwrap().clone();
        parts.executor.agents.runtimes = Runtimes::new(vec![Arc::clone(&self.runtime)]);
        assert!(self.to.agents.set(parts).is_ok());
        Ok(Extensions::default())
    }
}

/// Dynamic steps whose agents work on `runtime`, for docker.
pub fn plugins(planner: Script, runtime: Arc<dyn AgentRuntime>) -> Vec<Box<dyn Plugin>> {
    let llms: Arc<dyn LlmProvider> = Arc::new(planner);
    // The model that judges the agents' answers is not the planner.
    let (from, to) = (Arc::new(Links::default()), Arc::new(Links::default()));
    assert!(to.support.set(AgentSupport { llms: Some(llms), ..AgentSupport::default() }).is_ok());
    let quick = Duration::from_millis(5);
    let pace = Pace { look: quick, step: quick, ..Pace::default() };
    vec![
        Box::new(AgentsPlugin::new(Arc::clone(&from))),
        Box::new(WithAgents { runtime, from, to: Arc::clone(&to) }),
        Box::new(DynamicPlugin::paced(to, pace)),
    ]
}

async fn api(answers: Vec<Value>) -> Api {
    let planner = Script(Arc::new(Mutex::new(answers.into())));
    Api::from(Foundation::memory(&[]).unwrap(), plugins(planner, Arc::new(Quick))).await
}

#[tokio::test]
async fn a_plan_is_approved_worked_off_and_shown() {
    let job = json!({
        "id": "code", "category": "execution", "agent_id": "coder", "title": "Write it", "prompt": "do it",
        "depends_on": [],
    });
    let api = api(vec![
        json!({ "summary": "one job", "actions": [{ "kind": "add_jobs", "jobs": [job] }] }),
        json!({ "summary": "it is done", "actions": [{ "kind": "finish", "text": "all done" }] }),
    ])
    .await;
    let agent = json!({ "id": "coder", "name": "Coder", "image": "i", "default_runtime": "docker" });
    api.post("/api/v1/agents", agent).await.expect(201);
    let step = json!({
        "id": "develop", "type": "dynamic", "automation": "plan",
        "agent_pool": [{ "agent_id": "coder", "max_instances": 1, "categories": ["execution"] }],
    });
    api.post("/api/v1/workflows", json!({ "id": "dyn", "name": "Dyn", "steps": [step] })).await.expect(201);
    let started = api.post("/api/v1/workflows/runs", json!({ "workflow_id": "dyn", "user_request": "build it" })).await;
    assert!(started.status.is_success(), "{}", started.json());
    let started = started.json();
    let id = started["id"].as_str().unwrap();
    let path = format!("/api/v1/workflows/runs/{id}");

    let waiting = api.until(&path, "/status", "waiting_approval").await;
    assert_eq!(waiting["approval_status"], "pending");
    let gate = &waiting["interrupt_payload"];
    assert_eq!((&gate["type"], &gate["step_id"]), (&json!("dynamic_approval"), &json!("develop")));
    assert_eq!(gate["plan"], "[plan] one job");
    assert_eq!(gate["decisions"][0]["payload"]["actions"][0]["jobs"][0]["id"], "code");
    assert_eq!(waiting["dynamic_jobs"], json!({}), "nobody works before the approval");

    let approved = api.post(&format!("{path}/approve"), json!({})).await;
    assert!(approved.status.is_success(), "{}", approved.json());
    let done = api.until(&path, "/status", "completed").await;
    assert_eq!(done["interrupt_payload"], json!({}));
    let record = &done["dynamic"]["develop"];
    let planned = &record["jobs"][0];
    assert_eq!((&planned["status"], &planned["title"]), (&json!("finished"), &json!("Write it")), "{record}");
    let jobs = done["dynamic_jobs"].as_object().unwrap();
    assert_eq!(jobs.len(), 1, "{done}");
    let (run_id, row) = jobs.iter().next().unwrap();
    assert_eq!((&row["status"], &row["job_id"]), (&json!("completed"), &json!("code")));
    assert!(planned.to_string().contains(run_id.as_str()), "{planned} does not name its run {run_id}");
    assert_eq!(done["steps"][0]["status"], "finished");
    let result = &done["intermediate_outputs"]["develop"];
    assert_eq!((&result["token_budget"], &result["budget_exceeded"]), (&json!(null), &json!(false)), "{result}");
    assert_eq!(result["usage_unknown_jobs"], json!(["code"]));
}

#[tokio::test]
async fn a_token_budget_that_is_none_is_refused_by_name() {
    let api = api(Vec::new()).await;
    for (budget, status) in [(json!(0), 422), (json!(-1), 422), (json!(1.5), 422), (json!(null), 201)] {
        let step = json!({ "id": "develop", "type": "dynamic", "limits": { "token_budget": budget } });
        let body = json!({ "id": "dyn", "name": "Dyn", "steps": [step] });
        let answer = api.post("/api/v1/workflows", body).await;
        let text = answer.json().to_string();
        assert_eq!(answer.status.as_u16(), status, "{text}");
        let named = text.contains("develop") && text.contains("limits.token_budget");
        assert!(status == 201 || named, "{text}");
    }
}
