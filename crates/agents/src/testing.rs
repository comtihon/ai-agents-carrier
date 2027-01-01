//! Fixtures for this crate's tests.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{
    AgentDefinition, BrainAccess, Caller, GitAccess, Permission, Run, Standing, Subject, Visibility as Seen,
};
use carrier_core::ports::{
    AgentTask, ChatMessage, ChatRequest, ChatResponse, ChatRole, Llm, LlmProvider, Repository, RunStore,
    ScriptWorkspace, SecretSource, TopicPolicy, Usage, UsageLog, UsageRecord, WorkspaceArchives,
};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_steps::TopicPublisher;
use carrier_store::memory::MemoryStore;

use crate::acp::granted::MachineAccess;
use crate::concurrency::Slots;
use crate::inbox::Inbox;
use crate::limits::LimitPolicy;
use crate::model::{AgentTaskRecord, Runner};
use crate::outcome::Judge;
use crate::ports::{BrokerAccess, GitHubTokens, GitServer, GitServers, GrantScope, Grants, SharedMemory, Visibility};
use crate::runners::RunnerHub;
use crate::runtimes::{Desk, LaunchOptions};
use crate::setup::access::{AccessLimit, Permissions};

pub fn agent(id: &str) -> AgentDefinition {
    agent_with(id, json!({}))
}

pub fn agent_with(id: &str, fields: Value) -> AgentDefinition {
    let mut value = json!({ "id": id });
    value.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

/// Secrets by name.
pub struct Secrets(pub &'static [(&'static str, &'static str)]);

#[async_trait]
impl SecretSource for Secrets {
    async fn get(&self, name: &str) -> Result<Option<String>> {
        Ok(self.0.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()))
    }
}

/// Answers chat requests from a script, in order; then fails.
pub struct ScriptedLlm {
    answers: Arc<Mutex<std::collections::VecDeque<Result<String>>>>,
    pub prompts: Arc<Mutex<Vec<String>>>,
}

impl ScriptedLlm {
    pub fn new(answers: impl IntoIterator<Item = Result<String>>) -> Self {
        Self { answers: Arc::new(Mutex::new(answers.into_iter().collect())), prompts: Arc::default() }
    }
}

#[async_trait]
impl Llm for ScriptedLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.prompts.lock().unwrap().push(request.messages.last().unwrap().content.clone());
        let next = self.answers.lock().unwrap().pop_front();
        let text = next.unwrap_or_else(|| Err(Error::Unavailable("script is over".into())))?;
        let usage = Usage { input_tokens: 3, output_tokens: 2, ..Usage::default() };
        Ok(ChatResponse { message: ChatMessage::new(ChatRole::Assistant, text), usage, model: "test".into() })
    }
}

impl LlmProvider for ScriptedLlm {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(Self { answers: self.answers.clone(), prompts: self.prompts.clone() }))
    }
    fn names(&self) -> Vec<String> {
        vec!["test".into()]
    }
}

/// Owners see and manage their own; public is seen by all.
pub struct Owners;

impl Visibility for Owners {
    fn can_see(&self, caller: &Caller, item: Standing<'_>) -> bool {
        item.ownership.visibility == Seen::Public || self.can_manage(caller, item)
    }
    fn can_edit(&self, caller: &Caller, item: Standing<'_>) -> bool {
        self.can_manage(caller, item)
    }
    fn can_manage(&self, caller: &Caller, item: Standing<'_>) -> bool {
        caller.subject().is_none_or(|s| item.ownership.owner_id.as_ref() == Some(&s.id))
    }
    fn can_change_visibility(&self, caller: &Caller, item: Standing<'_>) -> bool {
        self.can_manage(caller, item)
    }
}

pub fn user(id: &str, permissions: &[Permission]) -> Caller {
    let subject = Subject {
        id: id.into(),
        name: Some(id.to_uppercase()),
        email: None,
        is_super_admin: false,
        approvals: Default::default(),
        team: None,
        roles: Default::default(),
    };
    Caller::User { subject, permissions: permissions.iter().copied().collect() }
}

/// Grants that spell out what they are for.
#[derive(Default)]
pub struct Granting {
    pub broker: bool,
    pub refuse: bool,
    pub revoked: Mutex<Vec<String>>,
    pub minted: Mutex<Vec<(GrantScope, Value)>>,
}

impl Granting {
    fn mint(&self, scope: &GrantScope, name: &str, what: Value) -> Result<String> {
        if self.refuse {
            return Err(Error::Unavailable("no key".into()));
        }
        self.minted.lock().unwrap().push((scope.clone(), what));
        Ok(format!("grant-{name}"))
    }
}

#[async_trait]
impl Grants for Granting {
    fn broker_active(&self) -> bool {
        self.broker
    }
    async fn broker(&self, scope: &GrantScope, access: &BrokerAccess) -> Result<String> {
        self.mint(scope, "broker", json!(access))
    }
    async fn data_sources(
        &self,
        scope: &GrantScope,
        operations: &BTreeMap<String, Vec<String>>,
    ) -> Result<Option<String>> {
        self.mint(scope, "ds", json!(operations)).map(Some)
    }
    async fn brain(&self, scope: &GrantScope, access: BrainAccess, prefixes: &[String]) -> Result<Option<String>> {
        self.mint(scope, "brain", json!([access, prefixes])).map(Some)
    }
    async fn callback(&self, _: &GrantScope) -> Result<Option<String>> {
        Ok(None)
    }
    async fn revoke_scope(&self, scope: &str) -> Result<()> {
        self.revoked.lock().unwrap().push(scope.to_owned());
        Ok(())
    }
    async fn revoke_run(&self, run_id: &str) -> Result<()> {
        self.revoked.lock().unwrap().push(run_id.to_owned());
        Ok(())
    }
}

pub struct GitHub;

#[async_trait]
impl GitHubTokens for GitHub {
    async fn token(
        &self,
        repositories: Option<&[String]>,
        permissions: Option<&Permissions>,
    ) -> Result<Option<String>> {
        Ok(Some(format!("ghs {} {}", json!(repositories), json!(permissions))))
    }
}

/// The server `github`, with other tools than an add-on would name.
#[async_trait]
impl GitServers for GitHub {
    async fn server(&self, access: GitAccess) -> Result<Option<GitServer>> {
        let level = json!(access);
        let access = json!({"tools": [format!("{}_*", level.as_str().unwrap())], "permissions": {"contents": level}});
        Ok(Some(GitServer { name: "github".into(), access: AccessLimit::parse(&access)? }))
    }
}

/// No git integration.
pub struct NoGit;

#[async_trait]
impl GitServers for NoGit {
    async fn server(&self, _: GitAccess) -> Result<Option<GitServer>> {
        Ok(None)
    }
}

pub struct Memory;

#[async_trait]
impl SharedMemory for Memory {
    async fn namespace(&self, team: Option<&str>) -> Result<Option<String>> {
        Ok((team != Some("off")).then(|| "notes".into()))
    }
}

struct NoArchives;

#[async_trait]
impl WorkspaceArchives for NoArchives {
    async fn sign(&self, _: &str, _: &str, _: &[String]) -> Result<ScriptWorkspace> {
        Err(Error::Unavailable("no signing key".into()))
    }
}

/// Everything agents run with, in memory, and a run `r`.
pub struct Bench {
    pub store: MemoryStore,
    pub desk: Desk,
    pub agents: Arc<dyn Repository<AgentDefinition>>,
    pub runners: Arc<dyn Repository<Runner>>,
    pub hub: Arc<RunnerHub>,
    pub grants: Arc<Granting>,
    pub usage: Arc<Counted>,
}

/// What was reported as used.
#[derive(Default)]
pub struct Counted(pub Mutex<Vec<UsageRecord>>);

#[async_trait]
impl UsageLog for Counted {
    async fn record(&self, usage: UsageRecord) {
        self.0.lock().unwrap().push(usage);
    }
}

impl Bench {
    pub async fn new() -> Self {
        let store = MemoryStore::new();
        let agents: Arc<dyn Repository<AgentDefinition>> = Arc::new(store.repository());
        let runners: Arc<dyn Repository<Runner>> = Arc::new(store.repository());
        let leases = Arc::new(store.leases());
        let grants = Arc::new(Granting::default());
        let usage = Arc::new(Counted::default());
        let runs: Arc<dyn RunStore> = Arc::new(store.runs());
        runs.create(&Run::new("r", "w", "")).await.unwrap();
        let desk = Desk {
            runs,
            tasks: Arc::new(store.repository::<AgentTaskRecord>()),
            slots: Slots::new(leases.clone(), agents.clone(), runners.clone()),
            grants: grants.clone(),
            archives: Arc::new(NoArchives),
            publisher: TopicPublisher::new(None, TopicPolicy::default()),
            inbox: Inbox::default(),
            limits: LimitPolicy::default(),
            machine_access: MachineAccess::default(),
            judge: Judge { llm: Arc::new(ScriptedLlm::new([])), provider: None, model: None },
            values: Arc::new(store.key_values()),
            usage: usage.clone(),
        };
        let hub = Arc::new(RunnerHub::new("here", runners.clone(), leases));
        Self { store, desk, agents, runners, hub, grants, usage }
    }

    pub async fn state(&self) -> Object {
        self.desk.runs.get("r").await.unwrap().unwrap().state
    }

    pub async fn records(&self) -> Vec<AgentTaskRecord> {
        let mut records = self.desk.records_of("r").await.unwrap();
        records.sort_by_key(|r| r.created_at);
        records
    }

    /// A task of step `step` for `agent`, with its record.
    pub async fn task(&self, id: &str, step: &str, agent: AgentDefinition) -> AgentTask {
        if self.desk.tasks.get(id).await.unwrap().is_none() {
            let record = AgentTaskRecord {
                id: id.into(),
                run_id: "r".into(),
                step_id: step.into(),
                agent_id: agent.id.clone(),
                created_at: Some(chrono::Utc::now()),
                ..AgentTaskRecord::default()
            };
            self.desk.tasks.insert(&record).await.unwrap();
        }
        AgentTask {
            run_id: "r".into(),
            step_id: step.into(),
            agent,
            prompt: "go".into(),
            system_prompt: String::new(),
            mcp_servers: Vec::new(),
            env: Vec::new(),
            resume_from: None,
            options: LaunchOptions { task_id: id.into(), ..LaunchOptions::default() }.into_options(),
        }
    }

    pub async fn record(&self, id: &str) -> AgentTaskRecord {
        self.desk.tasks.get(id).await.unwrap().unwrap()
    }

    /// Have the wait of a task begun `seconds` earlier than it did.
    pub async fn age_wait(&self, id: &str, seconds: i64) {
        let mut record = self.record(id).await;
        record.wait.as_mut().unwrap().since -= chrono::TimeDelta::seconds(seconds);
        self.desk.tasks.put(&record).await.unwrap();
    }
}

/// What the Python runtimes send; see `tests/fixtures/python_hosts.py`.
pub fn python_hosts() -> Value {
    serde_json::from_str(include_str!("../tests/fixtures/hosts.json")).unwrap()
}

/// A request to Docker or Kubernetes, without the API version of Docker.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct HttpCall {
    pub method: String,
    pub path: String,
    pub query: Object,
    pub body: Value,
}

impl HttpCall {
    pub fn list(recorded: &Value) -> Vec<Self> {
        serde_json::from_value(recorded.clone()).unwrap()
    }

    /// `request` as a [`carrier_net::test_server::TestServer`] saw it.
    pub fn parse(request: &str) -> Self {
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        let mut line = head.split(' ');
        let method = line.next().unwrap().to_owned();
        let url = url::Url::parse(&format!("http://x{}", line.next().unwrap())).unwrap();
        let path = match url.path().strip_prefix("/v1.").and_then(|rest| rest.split_once('/')) {
            Some((_, path)) => format!("/{path}"),
            None => url.path().to_owned(),
        };
        let read = |text: &str| match text.starts_with(['{', '[']) {
            true => serde_json::from_str(text).unwrap(),
            false => json!(text),
        };
        let query = url.query_pairs().map(|(name, value)| (name.into_owned(), read(&value))).collect();
        Self { method, path, query, body: serde_json::from_str(body).unwrap_or_default() }
    }
}
