//! Fixtures for this crate's tests.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::model::{DataRef, WorkflowDefinition};
use carrier_core::ports::{
    ByteStream, ChatMessage, ChatRequest, ChatResponse, ChatRole, DataSourceCall, DataSources, DataStreams, Llm,
    LlmProvider, Messaging, OperationInfo, RecordStream, ScriptOutput, ScriptRequest, ScriptRunner, SecretSource,
    StreamOrigin, Usage,
};
use carrier_core::step::{BuildContext, Step, StepType};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeOutcome};
use carrier_store::MemoryStore;
use futures::{stream, StreamExt, TryStreamExt};

use crate::effects::Effects;
use crate::outcome::Outcome;
use crate::scripts::{PythonRunner, ScriptLibrary};

pub fn object(value: Value) -> Object {
    value.as_object().cloned().unwrap()
}

pub fn workflow(fields: Value) -> WorkflowDefinition {
    let mut value = json!({"id": "wf", "name": "Workflow"});
    value.as_object_mut().unwrap().extend(object(fields));
    serde_json::from_value(value).unwrap()
}

/// A step with id `s` unless `fields` names another.
pub fn step(kind: &dyn StepType, fields: Value) -> Step {
    let mut value = json!({"id": "s", "type": kind.info().name});
    value.as_object_mut().unwrap().extend(object(fields));
    serde_json::from_value(value).unwrap()
}

pub fn build(kind: &dyn StepType, fields: Value) -> Result<Arc<dyn Node>> {
    kind.build(&step(kind, fields), &BuildContext { workflow: &workflow(json!({"use_storage": true})) })
}

pub fn context(state: Value) -> NodeContext {
    NodeContext {
        run_id: "run-1".into(),
        node: "s".into(),
        id: 1,
        state: Arc::new(object(state)),
        visit: 1,
        attempt: 1,
        resume: None,
        scratch: None,
        recovered: false,
        lease: 0,
        cancel: Default::default(),
    }
}

/// Build a step and run it once.
pub async fn run(kind: &dyn StepType, fields: Value, state: Value) -> Outcome {
    build(kind, fields).unwrap().run(context(state)).await
}

/// The state update of a step that must succeed.
pub async fn done(kind: &dyn StepType, fields: Value, state: Value) -> Value {
    match run(kind, fields, state).await.unwrap() {
        NodeOutcome::Done(update) => update.into(),
        other => panic!("expected Done, got {other:?}"),
    }
}

/// The update and message of a step that must fail.
pub async fn failed(kind: &dyn StepType, fields: Value, state: Value) -> (Value, String) {
    match run(kind, fields, state).await.unwrap() {
        NodeOutcome::Failed { update, error } => (update.into(), error),
        other => panic!("expected Failed, got {other:?}"),
    }
}

/// The update and message of a step that must fail without failing the run.
pub async fn ignored(kind: &dyn StepType, fields: Value, state: Value) -> (Value, String) {
    match run(kind, fields, state).await.unwrap() {
        NodeOutcome::SoftFailed { update, error } => (update.into(), error),
        other => panic!("expected SoftFailed, got {other:?}"),
    }
}

pub fn effects() -> Effects {
    Effects::new(Arc::new(MemoryStore::new().key_values()))
}

/// A chat provider that keeps what was posted.
#[derive(Default)]
pub struct FakeChat {
    pub posts: Mutex<Vec<Value>>,
    pub history: Mutex<Vec<Value>>,
    pub reads: Mutex<Vec<Value>>,
    pub error: Option<Error>,
}

impl FakeChat {
    pub fn failing(error: Error) -> Self {
        Self { error: Some(error), ..Self::default() }
    }

    pub fn posts(&self) -> Vec<Value> {
        self.posts.lock().unwrap().clone()
    }

    fn check(&self) -> Result<()> {
        self.error.clone().map_or(Ok(()), Err)
    }
}

#[async_trait]
impl Messaging for FakeChat {
    fn name(&self) -> &'static str {
        "slack"
    }

    async fn post(&self, channel: &str, thread: Option<&str>, body: Value) -> Result<String> {
        self.check()?;
        let mut posts = self.posts.lock().unwrap();
        posts.push(json!({"channel": channel, "thread": thread, "body": body}));
        Ok(format!("{}.0", posts.len()))
    }

    async fn open_dm(&self, user_id: &str) -> Result<String> {
        self.check()?;
        Ok(format!("D-{user_id}"))
    }

    async fn history(
        &self,
        channel: &str,
        thread: Option<&str>,
        oldest: Option<&str>,
        limit: u32,
    ) -> Result<Vec<Value>> {
        self.check()?;
        self.reads.lock().unwrap().push(json!([channel, thread, oldest, limit]));
        Ok(self.history.lock().unwrap().clone())
    }

    async fn update(&self, _: &str, _: &str, _: Value) -> Result<()> {
        self.check()
    }

    async fn delete(&self, _: &str, _: &str) -> Result<()> {
        self.check()
    }
}

/// Answers from a script, in order, and keeps the prompts.
#[derive(Clone, Default)]
pub struct FakeLlm {
    answers: Arc<Mutex<VecDeque<Result<String>>>>,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl FakeLlm {
    pub fn new(answers: impl IntoIterator<Item = Result<String>>) -> Self {
        Self { answers: Arc::new(Mutex::new(answers.into_iter().collect())), ..Self::default() }
    }

    /// The last message of each request.
    pub fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

#[async_trait]
impl Llm for FakeLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.prompts.lock().unwrap().push(request.messages.last().unwrap().content.clone());
        let answer = self.answers.lock().unwrap().pop_front();
        let answer = answer.unwrap_or_else(|| Err(Error::Unavailable("no more answers".into())))?;
        let message = ChatMessage::new(ChatRole::Assistant, answer);
        Ok(ChatResponse { message, usage: Usage::default(), model: "m".into() })
    }
}

impl LlmProvider for FakeLlm {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(self.clone()))
    }

    fn names(&self) -> Vec<String> {
        vec!["fake".into()]
    }
}

/// Streams in memory; a missing one was swept.
#[derive(Default)]
pub struct FakeStreams {
    pub stored: Mutex<BTreeMap<String, Vec<u8>>>,
    pub pinned: Mutex<Vec<String>>,
    pub signed: bool,
    /// Why signing fails, although the storage could.
    pub sign_error: Option<Error>,
}

impl FakeStreams {
    pub async fn put(&self, records: Value) -> DataRef {
        let origin = StreamOrigin { source_id: "crm".into(), operation: "list".into(), ..StreamOrigin::default() };
        let records = records.as_array().unwrap().clone();
        self.write(origin, stream::iter(records.into_iter().map(Ok)).boxed()).await.unwrap()
    }

    pub fn sweep(&self) {
        self.stored.lock().unwrap().clear();
    }

    pub fn pinned(&self) -> Vec<String> {
        self.pinned.lock().unwrap().clone()
    }

    pub fn records(&self, id: &str) -> Vec<Value> {
        let text = String::from_utf8(self.stored.lock().unwrap()[id].clone()).unwrap();
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn get(&self, reference: &DataRef) -> Result<Vec<u8>> {
        let bytes = self.stored.lock().unwrap().get(&reference.id).cloned();
        bytes.ok_or_else(|| Error::NotFound(format!("data stream '{}' is gone", reference.id)))
    }
}

#[async_trait]
impl DataStreams for FakeStreams {
    async fn write(&self, origin: StreamOrigin, mut records: RecordStream) -> Result<DataRef> {
        let (mut bytes, mut items, mut truncated) = (Vec::new(), 0, false);
        while let Some(record) = records.try_next().await? {
            if origin.max_bytes.is_some_and(|max| bytes.len() as u64 >= max) {
                truncated = true;
                break;
            }
            bytes.extend(format!("{record}\n").into_bytes());
            items += 1;
        }
        let mut stored = self.stored.lock().unwrap();
        let id = format!("ds_{}", stored.len() + 1);
        let size = bytes.len();
        stored.insert(id.clone(), bytes);
        Ok(serde_json::from_value(json!({
            "id": id, "shape": origin.shape, "items": items, "bytes": size, "truncated": truncated,
            "source_id": origin.source_id, "operation": origin.operation,
        }))
        .unwrap())
    }

    async fn read(&self, reference: &DataRef) -> Result<ByteStream> {
        Ok(stream::iter([Ok(self.get(reference)?)]).boxed())
    }

    async fn pin(&self, reference: &DataRef) -> Result<()> {
        self.get(reference)?;
        self.pinned.lock().unwrap().push(reference.id.clone());
        Ok(())
    }

    async fn unpin(&self, reference: &DataRef) -> Result<()> {
        self.pinned.lock().unwrap().retain(|id| *id != reference.id);
        Ok(())
    }

    async fn signed_url(&self, reference: &DataRef, filename: &str) -> Result<Option<String>> {
        self.get(reference)?;
        if let Some(error) = &self.sign_error {
            return Err(error.clone());
        }
        Ok(self.signed.then(|| format!("https://storage.example/{filename}?sig=1")))
    }
}

type Answer = Box<dyn Fn(&DataSourceCall) -> Result<Value> + Send + Sync>;

/// Data sources whose operations are a function.
pub struct FakeSources {
    pub answer: Answer,
    pub info: OperationInfo,
    pub plan: Value,
    pub calls: Mutex<Vec<DataSourceCall>>,
}

impl FakeSources {
    pub fn new(answer: impl Fn(&DataSourceCall) -> Result<Value> + Send + Sync + 'static) -> Self {
        let info = OperationInfo { source_name: "CRM".into(), method: "GET".into(), ..OperationInfo::default() };
        Self { answer: Box::new(answer), info, plan: Value::Null, calls: Mutex::default() }
    }

    /// Whose one operation deletes `rows` rows.
    pub fn destructive(rows: u64) -> Self {
        let mut sources = Self::new(|_| Ok(json!({"deleted": true})));
        sources.info.destructive = true;
        sources.info.method = "DELETE".into();
        sources.plan = json!({
            "affected_rows": rows, "targets": ["DELETE https://crm/contacts/7"], "sample": ["7"],
            "change_kind": "delete", "details": {}, "rows_label": "row 7",
        });
        sources
    }

    pub fn params(&self) -> Vec<Value> {
        self.calls.lock().unwrap().iter().map(|call| call.params.clone().into()).collect()
    }
}

#[async_trait]
impl DataSources for FakeSources {
    async fn call(&self, call: DataSourceCall) -> Result<Value> {
        let answer = (self.answer)(&call);
        self.calls.lock().unwrap().push(call);
        answer
    }

    async fn is_destructive(&self, source: &str, _: &str) -> Result<bool> {
        if source == "missing" {
            return Err(Error::NotFound("Data source 'missing' not found".into()));
        }
        Ok(self.info.destructive)
    }

    async fn preview(&self, _: DataSourceCall) -> Result<Value> {
        Ok(self.plan.clone())
    }

    async fn records(&self, _: &Value) -> Result<ByteStream> {
        Err(Error::Unavailable("not in this test".into()))
    }

    async fn describe(&self, source: &str, _: &str, _: &str) -> Result<OperationInfo> {
        self.is_destructive(source, "").await?;
        Ok(self.info.clone())
    }
}

type Script = Box<dyn Fn(&ScriptRequest, Vec<Value>) -> Result<Value> + Send + Sync>;

/// Stands in for Python: a function of the request and its records.
pub struct FakeScripts(pub Script);

impl FakeScripts {
    pub fn new(script: impl Fn(&ScriptRequest, Vec<Value>) -> Result<Value> + Send + Sync + 'static) -> Self {
        Self(Box::new(script))
    }
}

#[async_trait]
impl ScriptRunner for FakeScripts {
    async fn run(&self, mut request: ScriptRequest) -> Result<Value> {
        let records = match request.records.take() {
            Some(records) => carrier_datasources::records::decode(records).try_collect().await?,
            None => Vec::new(),
        };
        (self.0)(&request, records)
    }

    async fn run_in_workspace(&self, request: ScriptRequest) -> Result<ScriptOutput> {
        Ok(ScriptOutput { output: self.run(request).await?, workspace: object(json!({"restore": "restored"})) })
    }
}

pub fn library(store: &MemoryStore) -> ScriptLibrary {
    ScriptLibrary::new(Arc::new(store.repository()))
}

/// `sandboxed` answers for isolated scripts; trusted ones return `"host"`.
pub fn python(store: &MemoryStore, streams: Arc<FakeStreams>, sandboxed: FakeScripts) -> PythonRunner {
    let host = FakeScripts::new(|_, _| Ok("host".into()));
    let timeout = std::time::Duration::from_secs(60);
    PythonRunner::new(library(store), Arc::new(sandboxed), Arc::new(host), streams, None, timeout)
}

pub struct Secrets(pub &'static [(&'static str, &'static str)]);

#[async_trait]
impl SecretSource for Secrets {
    async fn get(&self, name: &str) -> Result<Option<String>> {
        Ok(self.0.iter().find(|(known, _)| *known == name).map(|(_, value)| (*value).to_owned()))
    }
}
