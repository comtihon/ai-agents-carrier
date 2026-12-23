//! Doubles of the ports, shared by the tests of this crate.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{stream, StreamExt};
use wiremock::{Mock, MockServer, ResponseTemplate};

use carrier_core::model::DataRef;
use carrier_core::ports::{
    ByteStream, ChatMessage, ChatRequest, ChatResponse, ChatRole, DataStreams, Llm, RecordStream, ScriptRequest,
    ScriptRunner, ServiceIdentity, StreamOrigin, Usage,
};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::egress::{check_service_identity_target, EgressPolicy};
use carrier_net::gcp::AccessTokens;
use carrier_net::HttpClient;

use crate::compute::ComputePolicy;
use crate::credentials::{
    CredentialPolicy, Credentials, GoogleAccess, SecretStorage, SecretVault, WorkspaceAccount,
    WORKSPACE_SCOPES,
};
use crate::executor::Executor;
use crate::model::DataSourceDefinition;

struct Identities;

#[async_trait]
impl ServiceIdentity for Identities {
    async fn token(&self, identity: Option<&str>, url: &str) -> Result<String> {
        check_service_identity_target(url, &["crm.example".to_owned()])?;
        Ok(format!("identity:{}", identity.unwrap_or("default")))
    }
}

struct Tokens(&'static str);

#[async_trait]
impl AccessTokens for Tokens {
    async fn token(&self, scopes: &[&str]) -> Result<String> {
        Ok(format!("{}:{}", self.0, scopes.join(" ")))
    }
}

pub(crate) struct FakeVault;

impl FakeVault {
    pub fn sealed(value: &str, context: &str) -> String {
        format!("kms1:{context}|{value}")
    }
}

#[async_trait]
impl SecretVault for FakeVault {
    async fn config(&self, key: &str) -> Result<Option<String>> {
        Ok(match key {
            "CRM_TOKEN" => Some("sk-unit-test-crm".into()),
            "UNBOUND" => Some("sk-unit-test-unbound".into()),
            _ => None,
        })
    }

    async fn reference(&self, reference: &str) -> Result<Option<String>> {
        Ok((reference == "crm-ref").then(|| "sk-unit-test-crm".into()))
    }

    async fn seal(&self, value: &str, context: &str) -> Result<String> {
        Ok(Self::sealed(value, context))
    }

    async fn open(&self, sealed: &str, context: &str) -> Result<String> {
        let value = sealed.strip_prefix(&Self::sealed("", context)).map(str::to_owned);
        value.ok_or_else(|| Error::Forbidden("sealed for another context".into()))
    }
}

pub(crate) fn credentials(storage: SecretStorage) -> Credentials {
    let bound = |key: &str| (key.to_owned(), vec!["crm.example".to_owned()]);
    let google = GoogleAccess {
        own: Some(Arc::new(Tokens("own"))),
        project: Some("unit-project".into()),
        workspace: Some(WorkspaceAccount {
            email: "sheets@unit.example".into(),
            tokens: Arc::new(Tokens("workspace")),
            scopes: WORKSPACE_SCOPES.map(str::to_owned).to_vec(),
        }),
    };
    let policy = CredentialPolicy {
        storage,
        host_bindings: [bound("CRM_TOKEN"), bound("crm-ref")].into(),
    };
    Credentials::new(Arc::new(Identities), Arc::new(FakeVault), google, policy)
}

/// Streams in memory, with the ids `ds-0`, `ds-1`, ….
#[derive(Default)]
pub(crate) struct MemoryStreams {
    stored: Mutex<HashMap<String, String>>,
}

impl MemoryStreams {
    pub fn sweep(&self) {
        self.stored.lock().unwrap().clear();
    }

    pub fn len(&self) -> usize {
        self.stored.lock().unwrap().len()
    }
}

#[async_trait]
impl DataStreams for MemoryStreams {
    async fn write(&self, origin: StreamOrigin, mut records: RecordStream) -> Result<DataRef> {
        let mut text = String::new();
        let (mut items, mut truncated) = (0, false);
        while let Some(record) = records.next().await {
            let line = format!("{}\n", record?);
            if origin.max_bytes.is_some_and(|max| (text.len() + line.len()) as u64 > max) {
                truncated = true;
                break;
            }
            text.push_str(&line);
            items += 1;
        }
        let mut stored = self.stored.lock().unwrap();
        let id = format!("ds-{}", stored.len());
        let bytes = text.len() as u64;
        stored.insert(id.clone(), text);
        let mut reference: DataRef = serde_json::from_value(json!({ "id": id })).unwrap();
        reference.items = items;
        reference.bytes = bytes;
        reference.truncated = truncated;
        reference.shape = origin.shape;
        reference.source_id = origin.source_id;
        reference.operation = origin.operation;
        Ok(reference)
    }

    async fn read(&self, reference: &DataRef) -> Result<ByteStream> {
        let text = self.stored.lock().unwrap().get(&reference.id).cloned();
        let text = text.ok_or_else(|| Error::NotFound(format!("data stream '{}' is gone", reference.id)))?;
        Ok(stream::iter([Ok(text.into())]).boxed())
    }

    async fn pin(&self, _: &DataRef) -> Result<()> {
        Ok(())
    }

    async fn unpin(&self, _: &DataRef) -> Result<()> {
        Ok(())
    }
}

type Script = Box<dyn Fn(&str, &Object) -> Result<Value> + Send + Sync>;

/// Stands in for the sandbox: a function of the program and its `state`.
pub(crate) struct Scripts(pub Script);

#[async_trait]
impl ScriptRunner for Scripts {
    async fn run(&self, request: ScriptRequest) -> Result<Value> {
        let state = request.globals["state"].as_object().unwrap();
        (self.0)(&request.code, state)
    }
}

/// Answers in order, and keeps what it was asked.
#[derive(Default)]
pub(crate) struct FakeLlm {
    replies: Mutex<VecDeque<String>>,
    pub asked: Mutex<Vec<ChatRequest>>,
}

impl FakeLlm {
    pub fn new(replies: impl IntoIterator<Item = String>) -> Self {
        Self { replies: Mutex::new(replies.into_iter().collect()), asked: Mutex::default() }
    }
}

#[async_trait]
impl Llm for FakeLlm {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.asked.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front();
        let reply = reply.ok_or_else(|| Error::Unavailable("no reply left".into()))?;
        let message = ChatMessage::new(ChatRole::Assistant, reply);
        Ok(ChatResponse { message, usage: Usage::default(), model: "unit".into() })
    }
}

/// A client that may talk to the test server.
pub(crate) fn client() -> HttpClient {
    HttpClient::new(EgressPolicy { allowed_internal_hosts: vec!["127.0.0.1".into()] }).unwrap()
}

pub(crate) struct Bench {
    pub executor: Executor,
    pub streams: Arc<MemoryStreams>,
}

pub(crate) fn bench() -> Bench {
    bench_with(Scripts(Box::new(|_, _| Err(Error::Internal("no script expected".into())))), ComputePolicy::default())
}

pub(crate) fn bench_with(scripts: Scripts, policy: ComputePolicy) -> Bench {
    let streams = Arc::new(MemoryStreams::default());
    let credentials = Arc::new(credentials(SecretStorage::Plaintext));
    let executor = Executor::new(client(), credentials, streams.clone(), Arc::new(scripts), policy);
    Bench { executor, streams }
}

/// A source at `url`, given as its JSON without `id` and `base_url`.
pub(crate) fn source(url: &str, mut fields: Value) -> Arc<DataSourceDefinition> {
    fields["id"] = json!("crm");
    fields["base_url"] = json!(url);
    if fields.get("retries").is_none() {
        fields["retries"] = json!({"attempts": 1});
    }
    Arc::new(serde_json::from_value(fields).unwrap())
}

pub(crate) fn object(value: Value) -> Object {
    let Value::Object(fields) = value else { panic!("object expected") };
    fields
}

/// One request the fake API got.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub method: String,
    /// As sent, still encoded.
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    /// Null when there was none.
    pub body: Value,
}

impl Seen {
    fn of(request: &wiremock::Request) -> Self {
        let header = |(name, value): (&reqwest::header::HeaderName, &reqwest::header::HeaderValue)| {
            (name.to_string(), value.to_str().unwrap().to_owned())
        };
        Self {
            method: request.method.to_string(),
            path: request.url.path().to_owned(),
            query: request.url.query_pairs().into_owned().collect(),
            headers: request.headers.iter().map(header).collect(),
            body: serde_json::from_slice(&request.body).unwrap_or_default(),
        }
    }

    pub fn q(&self, name: &str) -> &str {
        self.query.get(name).map_or("", String::as_str)
    }
}

/// An API that answers every request with `answer`.
pub(crate) async fn api(answer: impl Fn(&Seen) -> ResponseTemplate + Send + Sync + 'static) -> MockServer {
    let server = MockServer::start().await;
    let respond = move |request: &wiremock::Request| answer(&Seen::of(request));
    Mock::given(wiremock::matchers::any()).respond_with(respond).mount(&server).await;
    server
}

pub(crate) async fn seen(server: &MockServer) -> Vec<Seen> {
    server.received_requests().await.unwrap().iter().map(Seen::of).collect()
}

pub(crate) fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

/// The Sheets API with one spreadsheet of one tab, `Projects`.
pub(crate) async fn spreadsheet(grid: Value) -> MockServer {
    api(move |r| match r.path.as_str() {
        "/v4/spreadsheets/f1" => {
            ok(json!({"sheets": [{"properties": {"sheetId": 7, "title": "Projects"}}], "namedRanges": []}))
        }
        "/v4/spreadsheets/f1/values:batchGet" => {
            ok(json!({"valueRanges": [{"values": [["old"]]}, {"range": "Projects!D9"}]}))
        }
        _ if r.method == "GET" => ok(json!({"range": "Projects!A1:Z4", "values": grid})),
        _ => ok(json!({"updated": true})),
    })
    .await
}

pub(crate) fn projects() -> Value {
    json!([["id", "status", "owner"], [1, "open", "ada"], [2, "closed"], ["3", "open", "bo"]])
}

/// A binding named `b` on that tab, as a client sends it.
pub(crate) fn binding_json(fields: Value) -> Value {
    let mut binding = json!({
        "name": "b", "document": {"file_id": "f1", "name": "Plan", "sheet": "Projects"},
        "schema": {"headers": ["id", "status", "owner"]},
    });
    binding.as_object_mut().unwrap().extend(object(fields));
    binding
}
