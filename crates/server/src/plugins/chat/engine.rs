//! What answers in the chat: a model, or an agent that is asked like one.
//!
//! An agent gets the conversation and the list of tools as its task, and
//! answers with a text or with the calls it wants. Carrier runs those, so the
//! same rules hold whatever answers. The agent's own access to MCP servers,
//! data sources and storage is taken away for it: that is not the caller's.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_agents::failure::AgentError;
use carrier_agents::model::WaitKind;
use carrier_agents::step::{AgentCall, AgentConfig, AgentExecutor, Answer, Origin, WorkflowScope};
use carrier_agents::tokens::Tokens;
use carrier_core::model::{
    AgentAddon, AgentDefinition, AgentProtocol, BrainAccess, Caller, Capabilities, Run, RunKind, RunStatus, RuntimeKind,
};
use carrier_core::ports::{
    ChatMessage, ChatRequest, ChatResponse, ChatRole, Llm, RunStore, ToolCall, Usage, UsageCount, UsageKey, UsageKind,
    UsageLog, UsageRecord,
};
use carrier_core::step::Step;
use carrier_core::{json, Error, Object, Result, Value};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::allowed::Allowed;
use super::tools::ASK_USER;
use crate::plugins::management::Ctx;
use crate::plugins::AgentParts;
use crate::sections::Engine;
use crate::spending;

/// Names the step agents of the chat work in.
const CHAT: &str = "chat";
const ANSWER: &str = "answer";
/// One answer of an agent. Shorter than what housekeeping takes for left
/// behind.
const MOST: Duration = Duration::from_secs(60 * 60);
/// How long somebody who chats waits in the queue of an agent, or for its
/// machine, before they are told.
const PATIENCE: Duration = Duration::from_secs(60);

const PROTOCOL: &str = "Answer the last message of the conversation below, as the assistant in it.\n\nYou can use the \
    tools listed below, and only those, by asking for them: answer with nothing but one JSON object\n\
    {\"tool_calls\": [{\"name\": \"<tool>\", \"arguments\": {…}}]}\nand you are asked again with the results. When you \
    need no more tools, answer with plain text for the user. Do not use tools of your own to change anything.";

/// What answers, and with which model of it.
pub struct Answering {
    pub llm: Arc<dyn Llm>,
    pub model: Option<String>,
    /// What it uses is counted already.
    pub is_counted: bool,
}

/// Find what `engine` names. `allowed`: what the caller may use.
pub async fn answering(ctx: &Ctx, engine: &Engine, allowed: Allowed) -> Result<Answering> {
    let filled = |text: &Option<String>| text.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned);
    if let Engine::Llm { provider, model } = engine {
        return Ok(Answering {
            llm: ctx.app.llms.get(filled(provider).as_deref())?,
            model: filled(model),
            is_counted: false,
        });
    }
    let missing = || Error::Unavailable("No agents can run here, so none can answer in the chat".into());
    let parts = ctx.links.agents.get().cloned().ok_or_else(missing)?;
    let agent = match engine {
        // Whoever chose it could see it; the ones who chat need not.
        Engine::Agent { agent_id } => parts.executor.agents.agents.get(agent_id).await?.ok_or_else(|| {
            Error::Unavailable(format!("The agent '{agent_id}' that should answer in the chat does not exist"))
        })?,
        Engine::Llm { .. } => return Err(Error::internal("a model is no agent")),
        Engine::Runtime { runner_id, pool_id, acp_agent, model } => {
            let agent = json!({ "id": "carrier-chat", "name": "Chat" });
            let mut agent: AgentDefinition = serde_json::from_value(agent).map_err(Error::internal)?;
            agent.default_runtime = if runner_id.is_some() { RuntimeKind::Runner } else { RuntimeKind::Pool };
            agent.protocol = AgentProtocol::Acp;
            agent.runner_id.clone_from(runner_id);
            agent.pool_id.clone_from(pool_id);
            agent.acp_agent = filled(acp_agent);
            if let Some(model) = filled(model) {
                agent.agent_input.insert("model".into(), model.into());
            }
            agent
        }
    };
    let agent = limited(agent, &allowed);
    let mut agents = parts.executor.agents.clone();
    agents.desk.usage = Arc::new(ChatUsage { caller: ctx.caller.clone(), log: Arc::clone(&ctx.app.usage) as _ });
    let llm = AgentLlm { parts, agents, runs: Arc::clone(&ctx.app.run_store), agent };
    Ok(Answering { llm: Arc::new(llm), model: None, is_counted: true })
}

/// `agent` with nothing of its own that the caller may not use.
fn limited(mut agent: AgentDefinition, allowed: &Allowed) -> AgentDefinition {
    agent.addons = agent
        .addons
        .into_iter()
        .filter_map(|addon| match addon {
            AgentAddon::Tools { hidden, mut tools } => {
                tools.retain(|name, _| allowed.program(name));
                Some(AgentAddon::Tools { hidden, tools })
            }
            AgentAddon::Mcp { .. } | AgentAddon::S3 { .. } | AgentAddon::Datasource { .. } => None,
        })
        .collect();
    agent.capabilities = Capabilities::default();
    agent.brain_access = BrainAccess::None;
    agent
}

/// Counts what an agent uses as spent in the chat by whoever chats. As work of
/// the agent it would be in statistics that others see.
struct ChatUsage {
    caller: Caller,
    log: Arc<dyn UsageLog>,
}

#[async_trait]
impl UsageLog for ChatUsage {
    async fn record(&self, usage: UsageRecord) {
        let UsageKey { agent_id, member_id, .. } = usage.key;
        let key = UsageKey { agent_id, member_id, ..spending::key(&self.caller, UsageKind::Chat) };
        self.log.record(UsageRecord { key, count: UsageCount { runs: 0, ..usage.count }, ..usage }).await;
    }
}

/// An agent asked like a model.
#[derive(Clone)]
struct AgentLlm {
    parts: AgentParts,
    /// Those of `parts`, with [`ChatUsage`].
    agents: AgentExecutor,
    runs: Arc<dyn RunStore>,
    agent: AgentDefinition,
}

#[async_trait]
impl Llm for AgentLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let cancel = CancellationToken::new();
        // Whoever stops waiting ends the agent's work, which needs time of its
        // own to be cleaned up.
        let _stop = cancel.clone().drop_guard();
        let work = self.clone();
        let task = task(&request);
        let answer = tokio::spawn(async move { work.run(task, &cancel).await }).await;
        answer.map_err(|error| Error::internal(format!("the agent of the chat stopped: {error}")))?
    }
}

impl AgentLlm {
    async fn run(self, task: String, cancel: &CancellationToken) -> Result<ChatResponse> {
        // What an agent does belongs to a run. This one is in no list, and
        // gone when the answer is there.
        // Its workflow is one that nobody can have made: views that name work by
        // its workflow show this without a name.
        let id = uuid::Uuid::new_v4().to_string();
        let mut run = Run::new(id.clone(), id, "An answer in the chat".to_owned());
        run.kind = RunKind::Job;
        self.runs.create(&run).await?;
        let answered = tokio::time::timeout(MOST, self.answer(&run.id, task, cancel)).await;
        self.clean_up(&run.id).await;
        answered.unwrap_or_else(|_| Err(Error::Unavailable("The agent took too long to answer".into())))
    }

    async fn answer(&self, run_id: &str, task: String, cancel: &CancellationToken) -> Result<ChatResponse> {
        let step = json!({ "id": CHAT, "type": "langgraph-agent", "agent_id": self.agent.id });
        let step: Step = serde_json::from_value(step).map_err(Error::internal)?;
        let config = AgentConfig::of(&step)?;
        let policy = config.policy(CHAT, Some(ANSWER))?;
        let state = Object::from_iter([("request".to_owned(), Value::String(task))]);
        let workflow = WorkflowScope { id: run_id.to_owned(), fail_on_quota: true, ..WorkflowScope::default() };
        let call = AgentCall {
            run_id,
            step_id: CHAT,
            task_id: &format!("{run_id}_{CHAT}"),
            visit: 1,
            workflow: &workflow,
            config: &config,
            policy: &policy,
            state: &state,
            origin: Origin::default(),
            mcp_access: Vec::new(),
            data_sources: BTreeMap::new(),
        };
        let mut waits_since = None;
        loop {
            let answer = self.agents.execute_with(&call, self.agent.clone(), cancel).await;
            return match answer.map_err(failure)? {
                Answer::Again { after } => {
                    match self.wait_of(run_id).await? {
                        Some(kind) if waits_since.get_or_insert_with(Instant::now).elapsed() >= PATIENCE => {
                            return Err(busy(kind));
                        }
                        Some(_) => {}
                        None => waits_since = None,
                    }
                    tokio::select! {
                        () = tokio::time::sleep(after) => {}
                        () = cancel.cancelled() => return Err(failure(AgentError::Cancelled)),
                    }
                    continue;
                }
                Answer::Done(output) => Ok(self.response(&output)),
                Answer::Questions { questions, .. } => {
                    let call = tool_call(0, ASK_USER, json!({ "questions": questions }));
                    Ok(self.said(ChatMessage { tool_calls: vec![call], ..text("") }, Usage::default()))
                }
                Answer::Detached { .. } => Err(Error::Unavailable(
                    "The agent's runtime reports results to a workflow step only; choose another one for the chat"
                        .into(),
                )),
            };
        }
    }

    /// What the agent waits for before it can begin.
    async fn wait_of(&self, run_id: &str) -> Result<Option<WaitKind>> {
        let of_run = Object::from_iter([("run_id".to_owned(), run_id.into())]);
        let tasks = self.agents.desk.tasks.find(of_run).await?;
        Ok(tasks.into_iter().find_map(|task| task.wait).map(|wait| wait.kind))
    }

    fn said(&self, message: ChatMessage, usage: Usage) -> ChatResponse {
        ChatResponse { message, usage, model: self.agent.model().unwrap_or(&self.agent.id).to_owned() }
    }

    fn response(&self, output: &Object) -> ChatResponse {
        let used = output.get(&format!("_agent_token_usage_{CHAT}"));
        let tokens = used.and_then(Tokens::read).unwrap_or_default();
        let usage = Usage {
            input_tokens: tokens.input - tokens.cached_input,
            cache_read_tokens: tokens.cached_input,
            output_tokens: tokens.output,
            cost_usd: used.and_then(|used| used["cost_usd"].as_f64()).unwrap_or_default(),
            ..Usage::default()
        };
        self.said(message(output.get(ANSWER).cloned().unwrap_or_default()), usage)
    }

    async fn clean_up(&self, run_id: &str) {
        let mut stopped = true;
        for runtime in self.agents.runtimes.all() {
            if let Err(error) = runtime.cleanup(run_id).await {
                stopped = false;
                tracing::warn!(runtime = ?runtime.kind(), %error, "could not stop an agent of the chat");
            }
        }
        let ended = async {
            if let Some(run) = self.runs.finish(run_id, RunStatus::Completed, None).await? {
                self.parts.cleanup.ended(&run).await?;
                // The records have the conversation in them, and tell the
                // sweep what is still to be stopped.
                if stopped {
                    self.parts.cleanup.deleted(&run).await?;
                }
            }
            self.runs.delete(run_id).await
        };
        if let Err(error) = ended.await {
            tracing::warn!(%error, "could not remove what an agent of the chat left");
        }
    }
}

/// Says nothing of who has the places.
fn busy(kind: WaitKind) -> Error {
    let why = match kind {
        WaitKind::Slot => "The agent that answers here is busy: it does as many tasks at once as it may",
        WaitKind::Pool => "No machine is free for the agent that answers here",
        WaitKind::Machine | WaitKind::Elsewhere => "The machine of the agent that answers here is not connected",
    };
    Error::Unavailable(format!("{why}. Send another message in a few minutes to go on."))
}

fn failure(error: AgentError) -> Error {
    match error {
        AgentError::Cancelled => Error::Unavailable("The answer was interrupted".into()),
        AgentError::Limited { limit, .. } => Error::Exhausted(limit.message),
        AgentError::Unmet(unmet) => Error::Upstream(unmet.reason),
        AgentError::Other(error) => error,
    }
}

fn text(content: impl Into<String>) -> ChatMessage {
    ChatMessage::new(ChatRole::Assistant, content)
}

fn tool_call(number: usize, name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: format!("{}-{number}", uuid::Uuid::new_v4().simple()), name: name.to_owned(), arguments }
}

/// The calls in what an agent answered.
fn calls(answer: &Value) -> Option<Vec<ToolCall>> {
    let list = answer.get("tool_calls").unwrap_or(answer).as_array().filter(|list| !list.is_empty())?;
    let call = |(number, call): (usize, &Value)| {
        let arguments = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
        Some(tool_call(number, call["name"].as_str()?, arguments))
    };
    list.iter().enumerate().map(call).collect()
}

fn message(answer: Value) -> ChatMessage {
    let read = match &answer {
        Value::String(said) => {
            let bare = said.trim().trim_start_matches("```json").trim_matches('`').trim();
            // A list alone may be what the user asked for.
            serde_json::from_str(bare).ok().filter(|value: &Value| value["tool_calls"].is_array())
        }
        other => Some(other.clone()),
    };
    match (read.as_ref().and_then(calls), answer) {
        (Some(tool_calls), _) => ChatMessage { tool_calls, ..text("") },
        (None, Value::String(said)) => text(said),
        (None, Value::Null) => text(""),
        (None, other) => text(other.to_string()),
    }
}

/// The request as one text.
fn task(request: &ChatRequest) -> String {
    let mut parts = vec![PROTOCOL.to_owned()];
    let (system, said): (Vec<_>, Vec<_>) = request.messages.iter().partition(|m| m.role == ChatRole::System);
    parts.extend(system.iter().map(|message| format!("# Instructions\n\n{}", message.content)));
    let mut tools = "# Tools\n".to_owned();
    for tool in &request.tools {
        tools.push_str(&format!("\n## {}\n{}\nArguments: {}\n", tool.name, tool.description, tool.input_schema));
    }
    parts.push(tools);
    let mut lines = "# Conversation\n".to_owned();
    for message in said {
        let who = match message.role {
            ChatRole::User => "User",
            ChatRole::Tool => "Result of a tool",
            _ => "Assistant",
        };
        lines.push_str(&format!("\n[{who}]\n"));
        if !message.content.is_empty() {
            lines.push_str(&message.content);
            lines.push('\n');
        }
        if !message.tool_calls.is_empty() {
            let calls = message.tool_calls.iter().map(|c| json!({ "name": c.name, "arguments": c.arguments }));
            lines.push_str(&format!("{}\n", json!({ "tool_calls": calls.collect::<Vec<_>>() })));
        }
    }
    parts.push(lines);
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use carrier_core::model::{ApprovalLevel, Subject, TeamRole};

    use super::*;

    #[test]
    fn an_agent_calls_tools_in_its_text() {
        let calls = "```json\n{\"tool_calls\": [{\"name\": \"list_runs\", \"arguments\": {\"limit\": 2}}, {\"name\": \"x\"}]}\n```";
        for answer in [
            json!(calls),
            json!({ "tool_calls": [{ "name": "list_runs", "arguments": { "limit": 2 } }, { "name": "x" }] }),
        ] {
            let message = message(answer);
            let called: Vec<_> = message.tool_calls.iter().map(|c| (c.name.as_str(), c.arguments.clone())).collect();
            assert_eq!(called, [("list_runs", json!({ "limit": 2 })), ("x", json!({}))]);
            assert_eq!(message.content, "");
        }
        for plain in ["Done.", "[1, 2]", "{\"tool_calls\": 1}"] {
            assert_eq!((message(json!(plain)).content.as_str(), message(json!(plain)).tool_calls.len()), (plain, 0));
        }
    }

    #[test]
    fn the_task_has_the_tools_and_who_said_what() {
        let spec = carrier_core::ports::ToolSpec {
            name: "list_runs".into(),
            description: "Lists.".into(),
            input_schema: json!({ "type": "object" }),
        };
        let messages = vec![
            ChatMessage::new(ChatRole::System, "Be kind."),
            ChatMessage::new(ChatRole::User, "Runs?"),
            ChatMessage { tool_calls: vec![tool_call(0, "list_runs", json!({}))], ..text("") },
            ChatMessage::new(ChatRole::Tool, "none"),
        ];
        let task = task(&ChatRequest { messages, tools: vec![spec], ..ChatRequest::default() });
        let order =
            ["Be kind.", "## list_runs", "[User]\nRuns?", "[Assistant]\n{\"tool_calls\"", "[Result of a tool]\nnone"];
        let places: Vec<_> = order.iter().map(|part| task.find(part).unwrap()).collect();
        assert!(places.is_sorted(), "{task}");
    }

    #[tokio::test]
    async fn the_work_of_an_agent_counts_for_whoever_chats() {
        #[derive(Default)]
        struct Log(std::sync::Mutex<Vec<UsageRecord>>);
        #[async_trait]
        impl UsageLog for Log {
            async fn record(&self, usage: UsageRecord) {
                self.0.lock().unwrap().push(usage);
            }
        }
        let some = |text: &str| Some(text.to_owned());
        let subject = Subject {
            id: "ann".into(),
            name: None,
            email: None,
            is_super_admin: false,
            team: Some(("t".into(), TeamRole::Member)),
            roles: Default::default(),
            approvals: ApprovalLevel::All,
        };
        let log = Arc::new(Log::default());
        let usage =
            ChatUsage { caller: Caller::User { subject, permissions: Default::default() }, log: Arc::clone(&log) as _ };
        let key =
            UsageKey { kind: UsageKind::Agent, workflow_id: some("w"), agent_id: some("a"), ..UsageKey::default() };
        usage.record(UsageRecord::now(key, UsageCount { runs: 1, input_tokens: 5, ..UsageCount::once() })).await;
        let counted = log.0.lock().unwrap().pop().unwrap();
        let expected = UsageKey {
            kind: UsageKind::Chat,
            agent_id: some("a"),
            user_id: some("ann"),
            team_id: some("t"),
            ..UsageKey::default()
        };
        assert_eq!((counted.key, counted.count.runs, counted.count.input_tokens), (expected, 0, 5));
    }

    #[test]
    fn an_agent_keeps_only_the_programs_that_are_allowed() {
        let agent = json!({ "id": "a", "brain_access": "write", "capabilities": { "git": "write" }, "addons": [
            { "type": "mcp", "servers": { "jira": true } },
            { "type": "tools", "tools": { "gh": true, "kubectl": true } },
            { "type": "datasource", "source_id": "s", "allowed_operations": ["x"] },
        ] });
        let agent: AgentDefinition = serde_json::from_value(agent).unwrap();
        assert!(agent.capabilities.git.is_some());
        let agent = limited(agent, &Allowed::new(Some(&["cli:gh".to_owned()])));
        assert_eq!(json!(agent.addons), json!([{ "type": "tools", "hidden": false, "tools": { "gh": true } }]));
        assert_eq!(agent.brain_access, BrainAccess::None);
        assert!(agent.capabilities.git.is_none());
    }
}
