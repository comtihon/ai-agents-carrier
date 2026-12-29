//! Everything outside carrier. It outlives the process under test.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carrier_core::ports::{
    ByteStream, ChatMessage, ChatRequest, ChatResponse, ChatRole, DataSourceCall, DataSources, DataStreams, Llm,
    LlmProvider, McpTools, Messaging, OperationInfo, ScriptRequest, ScriptRunner, SecretSource, StreamOrigin, ToolSpec,
    Usage,
};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_datasources::records;
use futures::{stream, StreamExt, TryStreamExt};

type Script = Box<dyn Fn(&Object, Vec<Value>) -> Value + Send + Sync>;

#[derive(Default)]
pub struct Outside {
    /// What the script of a step returns, given state and records.
    scripts: Mutex<BTreeMap<String, Script>>,
    /// Steps whose script never returns.
    pub stuck: Mutex<BTreeSet<String>>,
    /// Steps whose scripts ran, in order.
    pub ran: Mutex<Vec<String>>,
    /// Answers of the model by a phrase of the prompt.
    pub answers: Mutex<Vec<(&'static str, &'static str)>>,
    /// Calls of the model that fail before it answers again.
    pub outages: Mutex<u32>,
    /// Channel and text of every chat message.
    pub posts: Mutex<Vec<(String, String)>>,
    /// The records every data source holds.
    pub rows: Mutex<Vec<Value>>,
    /// `source.operation` of every call.
    pub calls: Mutex<Vec<String>>,
}

impl Outside {
    pub fn script(&self, step: &str, run: impl Fn(&Object, Vec<Value>) -> Value + Send + Sync + 'static) {
        self.scripts.lock().unwrap().insert(step.into(), Box::new(run));
    }

    pub fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }

    pub fn times(&self, step: &str) -> usize {
        self.ran.lock().unwrap().iter().filter(|ran| *ran == step).count()
    }

    pub fn posted_to(&self, channel: &str) -> Vec<String> {
        let posts = self.posts.lock().unwrap();
        posts.iter().filter(|(to, _)| to == channel).map(|(_, text)| text.clone()).collect()
    }
}

/// The view one process has of [`Outside`].
#[derive(Clone)]
pub struct Window(pub Arc<Outside>, pub Arc<dyn DataStreams>);

#[async_trait]
impl ScriptRunner for Window {
    async fn run(&self, mut request: ScriptRequest) -> Result<Value> {
        self.0.ran.lock().unwrap().push(request.step_id.clone());
        let stuck = self.0.stuck.lock().unwrap().contains(&request.step_id);
        if stuck {
            std::future::pending::<()>().await;
        }
        let records = match request.records.take() {
            Some(lines) => records::decode(lines).try_collect().await?,
            None => Vec::new(),
        };
        let state = request.globals["state"].as_object().cloned().unwrap_or_default();
        let scripts = self.0.scripts.lock().unwrap();
        let script = scripts.get(&request.step_id);
        script.map(|script| script(&state, records)).ok_or_else(|| Error::Upstream("NameError".into()))
    }
}

#[async_trait]
impl Llm for Window {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        let prompt: Vec<&str> = request.messages.iter().map(|m| m.content.as_str()).collect();
        let prompt = prompt.join("\n");
        let down = {
            let mut outages = self.0.outages.lock().unwrap();
            let down = *outages > 0;
            *outages = outages.saturating_sub(1);
            down
        };
        if down {
            return Err(Error::Unavailable("overloaded".into()));
        }
        let answers = self.0.answers.lock().unwrap();
        let answer = answers.iter().find(|(phrase, _)| prompt.contains(phrase)).map(|(_, answer)| *answer);
        let answer = answer.ok_or_else(|| Error::Unavailable(format!("no answer to: {prompt}")))?;
        let message = ChatMessage::new(ChatRole::Assistant, answer);
        Ok(ChatResponse { message, usage: Usage::default(), model: "m".into() })
    }
}

impl LlmProvider for Window {
    fn get(&self, _: Option<&str>) -> Result<Arc<dyn Llm>> {
        Ok(Arc::new(self.clone()))
    }

    fn names(&self) -> Vec<String> {
        vec!["fake".into()]
    }
}

#[async_trait]
impl Messaging for Window {
    fn name(&self) -> &'static str {
        "slack"
    }

    async fn post(&self, channel: &str, _: Option<&str>, body: Value) -> Result<String> {
        let mut posts = self.0.posts.lock().unwrap();
        posts.push((channel.into(), body["text"].as_str().unwrap_or_default().into()));
        Ok(format!("{}.0", posts.len()))
    }

    async fn open_dm(&self, user_id: &str) -> Result<String> {
        Ok(format!("D-{user_id}"))
    }

    async fn history(&self, _: &str, _: Option<&str>, _: Option<&str>, _: u32) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }

    async fn update(&self, _: &str, _: &str, _: Value) -> Result<()> {
        Ok(())
    }

    async fn delete(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}

/// `list` returns the rows; `delete` takes them away and needs an approval.
#[async_trait]
impl DataSources for Window {
    async fn call(&self, call: DataSourceCall) -> Result<Value> {
        self.0.calls.lock().unwrap().push(format!("{}.{}", call.source, call.operation));
        let rows = self.0.rows.lock().unwrap().clone();
        if call.operation == "delete" {
            self.0.rows.lock().unwrap().clear();
        }
        let origin = StreamOrigin { source_id: call.source, operation: call.operation, ..StreamOrigin::default() };
        Ok(self.1.write(origin, stream::iter(rows.into_iter().map(Ok)).boxed()).await?.to_state())
    }

    async fn is_destructive(&self, _: &str, operation: &str) -> Result<bool> {
        Ok(operation == "delete")
    }

    async fn preview(&self, _: DataSourceCall) -> Result<Value> {
        let rows = self.0.rows.lock().unwrap().len();
        Ok(json!({
            "affected_rows": rows, "targets": ["DELETE https://crm/contacts"], "sample": [],
            "change_kind": "delete", "details": {}, "rows_label": "",
        }))
    }

    async fn records(&self, _: &Value) -> Result<ByteStream> {
        Err(Error::Unavailable("not in this test".into()))
    }

    async fn describe(&self, source: &str, operation: &str, _: &str) -> Result<OperationInfo> {
        let destructive = self.is_destructive(source, operation).await?;
        Ok(OperationInfo { source_name: source.into(), method: "GET".into(), destructive, ..OperationInfo::default() })
    }
}

#[async_trait]
impl McpTools for Window {
    async fn list(&self) -> Result<Vec<ToolSpec>> {
        Ok(Vec::new())
    }

    async fn call(&self, tool: &str, _: Object) -> Result<Value> {
        Err(Error::NotFound(format!("no tool '{tool}'")))
    }
}

#[async_trait]
impl SecretSource for Window {
    async fn get(&self, _: &str) -> Result<Option<String>> {
        Ok(None)
    }
}
