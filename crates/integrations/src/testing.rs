//! Fakes shared by the tests of this crate.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::model::{Document, Run, RunStatus, RunnerWorkspace};
use carrier_core::ports::{
    KeyValueStore, Repository, RunFilter, RunGroup, RunStarter, RunStore, SecretSource, StartRun, Versioned,
};
use carrier_core::step::{BuildContext, Step, StepType};
use carrier_core::{Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError, NodeOutcome};
use carrier_net::{HttpClient, HttpOptions};
use chrono::{DateTime, Utc};
use tokio::time::Instant;

use crate::shared::secrets::{KeyService, Vault};
use crate::shared::settings::Clients;

type Entry = (Value, Option<Instant>);

/// Key-value store in memory; expiry follows tokio's clock.
#[derive(Default)]
pub struct MemoryKv(Mutex<HashMap<(String, String), Entry>>);

impl MemoryKv {
    fn live(entry: &Entry) -> bool {
        entry.1.is_none_or(|until| Instant::now() < until)
    }
}

#[async_trait]
impl KeyValueStore for MemoryKv {
    async fn get(&self, ns: &str, key: &str) -> Result<Option<Value>> {
        let map = self.0.lock().unwrap();
        Ok(map.get(&(ns.into(), key.into())).filter(|e| Self::live(e)).map(|e| e.0.clone()))
    }
    async fn set(&self, ns: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<()> {
        let until = ttl.map(|t| Instant::now() + t);
        self.0.lock().unwrap().insert((ns.into(), key.into()), (value, until));
        Ok(())
    }
    async fn set_once(&self, ns: &str, key: &str, value: Value, ttl: Option<Duration>) -> Result<bool> {
        if self.get(ns, key).await?.is_some() {
            return Ok(false);
        }
        self.set(ns, key, value, ttl).await.map(|()| true)
    }
    async fn take(&self, ns: &str, key: &str) -> Result<Option<Value>> {
        let value = self.get(ns, key).await?;
        self.delete(ns, key).await?;
        Ok(value)
    }
    async fn delete(&self, ns: &str, key: &str) -> Result<bool> {
        Ok(self.0.lock().unwrap().remove(&(ns.into(), key.into())).is_some())
    }
    async fn keys(&self, ns: &str) -> Result<Vec<String>> {
        let map = self.0.lock().unwrap();
        Ok(map.iter().filter(|(k, e)| k.0 == ns && Self::live(e)).map(|(k, _)| k.1.clone()).collect())
    }
}

type Interference<T> = Box<dyn FnOnce(&mut BTreeMap<String, T>) + Send>;

/// Definitions in memory. The second part is done by somebody else, once,
/// right before the next [`Repository::replace_version`]. The third: items a
/// list leaves out, as a store does with those it cannot read.
pub struct MemoryRepo<T>(pub Mutex<BTreeMap<String, T>>, pub Mutex<Option<Interference<T>>>, Mutex<Vec<String>>);

impl<T> MemoryRepo<T> {
    pub fn hide(&self, id: &str) {
        self.2.lock().unwrap().push(id.to_owned());
    }
}

impl<T> Default for MemoryRepo<T> {
    fn default() -> Self {
        Self(Mutex::default(), Mutex::default(), Mutex::default())
    }
}

#[async_trait]
impl<T: Document> Repository<T> for MemoryRepo<T> {
    async fn get(&self, id: &str) -> Result<Option<T>> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }
    async fn list(&self) -> Result<Vec<T>> {
        let hidden = self.2.lock().unwrap().clone();
        Ok(self.0.lock().unwrap().values().filter(|item| !hidden.iter().any(|id| id == item.id())).cloned().collect())
    }
    async fn find(&self, filter: Object) -> Result<Vec<T>> {
        let matches = |item: &T| {
            let json = serde_json::to_value(item).unwrap();
            filter.iter().all(|(path, want)| json.pointer(&format!("/{}", path.replace('.', "/"))) == Some(want))
        };
        Ok(self.0.lock().unwrap().values().filter(|i| matches(i)).cloned().collect())
    }
    async fn insert(&self, item: &T) -> Result<()> {
        if self.get(item.id()).await?.is_some() {
            return Err(Error::Conflict(format!("{} exists", item.id())));
        }
        self.put(item).await
    }
    async fn put(&self, item: &T) -> Result<()> {
        // Through JSON, as a database would: what does not round-trip shows.
        let stored = serde_json::from_value(serde_json::to_value(item).unwrap()).unwrap();
        self.0.lock().unwrap().insert(item.id().to_owned(), stored);
        Ok(())
    }
    async fn replace_if(&self, item: &T, field: &str, expected: &Value) -> Result<bool> {
        let current = self.get(item.id()).await?.map(|c| serde_json::to_value(c).unwrap());
        // As in the database, a missing field equals null.
        if current.is_none_or(|c| c.get(field).unwrap_or(&Value::Null) != expected) {
            return Ok(false);
        }
        self.put(item).await.map(|()| true)
    }
    async fn delete(&self, id: &str) -> Result<bool> {
        Ok(self.0.lock().unwrap().remove(id).is_some())
    }
    async fn get_versioned(&self, id: &str) -> Result<Option<Versioned<T>>> {
        let item = self.get(id).await?;
        Ok(item.map(|item| Versioned { version: serde_json::to_value(&item).unwrap(), item }))
    }
    async fn replace_version(&self, item: &T, version: &Value) -> Result<bool> {
        if let Some(interfere) = self.1.lock().unwrap().take() {
            interfere(&mut self.0.lock().unwrap());
        }
        let current = self.get(item.id()).await?.map(|current| serde_json::to_value(current).unwrap());
        if current.as_ref() != Some(version) {
            return Ok(false);
        }
        self.put(item).await.map(|()| true)
    }
}

/// "Encrypts" by storing key and authenticated data in front of the text.
pub struct FakeKms;

#[async_trait]
impl KeyService for FakeKms {
    async fn encrypt(&self, key: &str, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        Ok([key.as_bytes(), b"|", aad, b"|", plaintext].concat())
    }
    async fn decrypt(&self, key: &str, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let prefix = [key.as_bytes(), b"|", aad, b"|"].concat();
        let plain = ciphertext.strip_prefix(prefix.as_slice()).map(<[u8]>::to_vec);
        plain.ok_or_else(|| Error::Upstream("KMS refused".into()))
    }
}

/// Secrets from a table.
#[derive(Default)]
pub struct Secrets(pub HashMap<String, String>);

#[async_trait]
impl SecretSource for Secrets {
    async fn get(&self, name: &str) -> Result<Option<String>> {
        Ok(self.0.get(name).cloned())
    }
}

/// A vault with a key, one reference `ref-1` bound to `hosts`.
pub fn vault(hosts: &[&str]) -> Vault {
    let hosts = hosts.iter().map(|h| (*h).to_owned()).collect();
    Vault {
        keys: Arc::new(FakeKms),
        refs: Arc::new(Secrets(HashMap::from([("ref-1".to_owned(), "from-ref".to_owned())]))),
        kms_key: Some("key".into()),
        local_key: None,
        bindings: Arc::new(BTreeMap::from([("ref-1".to_owned(), hosts)])),
    }
}

/// Clients that may reach loopback.
pub fn clients() -> Clients {
    let http = HttpClient::trusted(HttpOptions::default()).unwrap();
    Clients { trusted: http.clone(), guarded: http }
}

/// Records the runs it is asked to start; refuses duplicates and what `refuse` names.
#[derive(Default)]
pub struct Starter {
    /// Where the started runs become visible.
    pub runs: Arc<Runs>,
    pub started: Mutex<Vec<StartRun>>,
    pub refuse: Mutex<Option<Error>>,
    /// What waiting runs show a person.
    pub cards: Mutex<HashMap<String, Object>>,
    /// Somebody answers them right before they are withdrawn.
    pub answers: Mutex<bool>,
}

impl Starter {
    pub fn requests(&self) -> Vec<StartRun> {
        self.started.lock().unwrap().clone()
    }
}

#[async_trait]
impl RunStarter for Starter {
    async fn card(&self, run_id: &str) -> Result<Option<Object>> {
        Ok(self.cards.lock().unwrap().get(run_id).cloned())
    }

    async fn withdraw(&self, run_id: &str, _: &str) -> Result<bool> {
        if *self.answers.lock().unwrap() {
            return Ok(false);
        }
        let was_open = self.cards.lock().unwrap().remove(run_id).is_some();
        for run in self.runs.0.lock().unwrap().iter_mut().filter(|run| was_open && run.id == run_id) {
            run.status = RunStatus::Cancelled;
        }
        Ok(was_open)
    }

    async fn start(&self, request: StartRun) -> Result<String> {
        if let Some(error) = self.refuse.lock().unwrap().clone() {
            return Err(error);
        }
        let mut started = self.started.lock().unwrap();
        let same = |a: &Option<String>, b: &Option<String>| a.is_some() && a == b;
        if started.iter().any(|r| {
            r.workflow_id == request.workflow_id
                && (same(&r.trigger_message_id, &request.trigger_message_id)
                    || same(&r.pr_head_dedup_key, &request.pr_head_dedup_key))
        }) {
            return Err(Error::Conflict("duplicate".into()));
        }
        let id = format!("run-{}", started.len() + 1);
        let mut run = Run::new(&id, &request.workflow_id, &request.user_request);
        run.state.clone_from(&request.state);
        run.pr_head_dedup_key.clone_from(&request.pr_head_dedup_key);
        run.trigger_message_id.clone_from(&request.trigger_message_id);
        self.runs.0.lock().unwrap().push(run);
        started.push(request);
        Ok(id)
    }

    async fn check(&self, _: &str) -> Result<()> {
        self.refuse.lock().unwrap().clone().map_or(Ok(()), Err)
    }
}

/// `value` as an object.
pub fn object(value: Value) -> Object {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// A workflow with these steps.
pub fn workflow(steps: Value) -> carrier_core::model::WorkflowDefinition {
    serde_json::from_value(carrier_core::json!({"id": "wf", "name": "wf", "steps": steps})).unwrap()
}

/// Build `step` as part of a workflow that also has `others`.
pub fn build(kind: &dyn StepType, step: Value, others: Value) -> Result<Arc<dyn Node>> {
    let mut steps = others.as_array().cloned().unwrap_or_default();
    steps.push(step.clone());
    let workflow = workflow(steps.into());
    let step: Step = serde_json::from_value(step).unwrap();
    kind.build(&step, &BuildContext { workflow: &workflow })
}

/// Run a node once in `state`.
pub async fn run(node: &Arc<dyn Node>, state: Value) -> Result<NodeOutcome, NodeError> {
    node.run(context(state)).await
}

/// The context of a first visit.
pub fn context(state: Value) -> NodeContext {
    NodeContext {
        run_id: "run-1".into(),
        node: "step".into(),
        id: 1,
        state: Arc::new(object(state)),
        visit: 1,
        attempt: 1,
        resume: None,
        scratch: None,
        recovered: false,
        lease: 0,
        cancel: tokio_util::sync::CancellationToken::new(),
    }
}

/// The update of a step that succeeded.
pub fn done(outcome: Result<NodeOutcome, NodeError>) -> Object {
    match outcome {
        Ok(NodeOutcome::Done(update)) => update,
        other => panic!("not done: {other:?}"),
    }
}

/// The message of a step that failed for good.
pub fn fatal(outcome: Result<NodeOutcome, NodeError>) -> String {
    match outcome {
        Err(NodeError::Fatal(message)) => message,
        other => panic!("not fatal: {other:?}"),
    }
}

type Answers = Arc<Mutex<HashMap<String, Vec<(u16, Value)>>>>;
/// Call → the `Link` header of its answers.
type Links = Arc<Mutex<HashMap<String, String>>>;
/// Request → the answer it changes, once.
type Changes = Arc<Mutex<HashMap<String, (String, u16, Value)>>>;
/// Answers what it knows, before the script is asked.
type Service = Box<dyn FnMut(&wiremock::Request) -> Option<(u16, Value)> + Send>;

/// A scripted JSON API. Requests nobody scripted get 404.
pub struct Api {
    pub server: wiremock::MockServer,
    answers: Answers,
    links: Links,
    changes: Changes,
    service: Arc<Mutex<Option<Service>>>,
}

impl Api {
    pub async fn start() -> Self {
        let server = wiremock::MockServer::start().await;
        let answers = Answers::default();
        let script = Arc::clone(&answers);
        let links = Links::default();
        let linked = Arc::clone(&links);
        let changes = Changes::default();
        let changing = Arc::clone(&changes);
        let service = Arc::<Mutex<Option<Service>>>::default();
        let serving = Arc::clone(&service);
        let respond = move |request: &wiremock::Request| {
            if let Some((status, body)) = serving.lock().unwrap().as_mut().and_then(|service| service(request)) {
                return wiremock::ResponseTemplate::new(status).set_body_json(body);
            }
            let method = &request.method;
            let path = request.url.path();
            let query = request.url.query().map(|q| format!("?{q}")).unwrap_or_default();
            let mut script = script.lock().unwrap();
            if let Some((call, status, body)) = changing.lock().unwrap().remove(&format!("{method} {path}")) {
                script.insert(call, vec![(status, body)]);
            }
            let key = [format!("{method} {path}{query}"), format!("{method} {path}")]
                .into_iter()
                .find(|key| script.contains_key(key));
            let link = key.as_ref().and_then(|key| linked.lock().unwrap().get(key).cloned());
            let Some(queue) = key.and_then(|key| script.get_mut(&key)) else {
                return wiremock::ResponseTemplate::new(404)
                    .set_body_json(carrier_core::json!({"message": "Not Found"}));
            };
            let (status, body) = if queue.len() > 1 { queue.remove(0) } else { queue[0].clone() };
            let mut template = wiremock::ResponseTemplate::new(status);
            if let Some(link) = link {
                template = template.insert_header("link", link);
            }
            match body {
                Value::Null => template,
                // Raw text, with its content type in front.
                Value::String(text) => match text.split_once('\n') {
                    Some((mime, body)) if mime.contains('/') => template.set_body_raw(body, mime),
                    _ => template.set_body_string(text),
                },
                json => template.set_body_json(json),
            }
        };
        wiremock::Mock::given(wiremock::matchers::any()).respond_with(respond).mount(&server).await;
        Self { server, answers, links, changes, service }
    }

    pub fn url(&self) -> String {
        self.server.uri()
    }

    /// Let `service` answer what it wants to.
    pub fn serve(&self, service: impl FnMut(&wiremock::Request) -> Option<(u16, Value)> + Send + 'static) {
        *self.service.lock().unwrap() = Some(Box::new(service));
    }

    /// Answer `METHOD /path` (query optional) with this from now on.
    pub fn on(&self, call: &str, status: u16, body: Value) -> &Self {
        self.answers.lock().unwrap().insert(call.to_owned(), vec![(status, body)]);
        self
    }

    /// Answer so once the earlier answers are used up.
    pub fn then(&self, call: &str, status: u16, body: Value) -> &Self {
        self.answers.lock().unwrap().entry(call.to_owned()).or_default().push((status, body));
        self
    }

    /// Send this `Link` header with the answers to `call`.
    pub fn link(&self, call: &str, link: &str) -> &Self {
        self.links.lock().unwrap().insert(call.to_owned(), link.to_owned());
        self
    }

    /// The next request `METHOD /path` changes the answer to `call`.
    pub fn when(&self, request: &str, call: &str, status: u16, body: Value) -> &Self {
        self.changes.lock().unwrap().insert(request.to_owned(), (call.to_owned(), status, body));
        self
    }

    pub async fn requests(&self) -> Vec<wiremock::Request> {
        self.server.received_requests().await.unwrap()
    }

    /// `METHOD /path` of every request that starts with `prefix`.
    pub async fn calls(&self, prefix: &str) -> Vec<String> {
        let all = self.requests().await;
        let calls = all.iter().map(|r| format!("{} {}", r.method, r.url.path()));
        calls.filter(|c| c.starts_with(prefix)).collect()
    }

    /// JSON bodies sent to `METHOD /path`.
    pub async fn bodies(&self, call: &str) -> Vec<Value> {
        let all = self.requests().await;
        let matching = all.iter().filter(|r| format!("{} {}", r.method, r.url.path()) == call);
        matching.map(|r| serde_json::from_slice(&r.body).unwrap_or_default()).collect()
    }
}

/// Google access without Google.
pub struct FixedToken;

#[async_trait]
impl carrier_net::gcp::AccessTokens for FixedToken {
    async fn token(&self, _: &[&str]) -> Result<String> {
        Ok("adc-token".into())
    }
}

/// Runs in memory; only what this crate asks of the store.
#[derive(Default)]
pub struct Runs(pub Mutex<Vec<Run>>);

fn unused<T>() -> Result<T> {
    Err(Error::internal("not used in these tests"))
}

#[async_trait]
impl RunStore for Runs {
    async fn get(&self, id: &str) -> Result<Option<Run>> {
        Ok(self.0.lock().unwrap().iter().find(|r| r.id == id).cloned())
    }
    async fn list(&self, filter: &RunFilter) -> Result<(Vec<Run>, u64)> {
        let wanted = |r: &&Run| {
            filter.workflow_ids.as_ref().is_none_or(|ids| ids.contains(&r.graph_id))
                && (filter.statuses.is_empty() || filter.statuses.contains(&r.status))
        };
        let mut found: Vec<Run> = self.0.lock().unwrap().iter().filter(wanted).cloned().collect();
        let total = found.len() as u64;
        found.sort_by_key(|run| std::cmp::Reverse(run.created_at));
        if filter.limit > 0 {
            found.truncate(filter.limit as usize);
        }
        Ok((found, total))
    }
    async fn find_by_dedup_key(&self, workflow: &str, key: &str) -> Result<Option<Run>> {
        let runs = self.0.lock().unwrap();
        Ok(runs.iter().find(|r| r.graph_id == workflow && r.pr_head_dedup_key.as_deref() == Some(key)).cloned())
    }
    async fn find_active_by_dedup_prefix(&self, workflow: &str, prefix: &str) -> Result<Option<Run>> {
        let active = |r: &&Run| {
            r.graph_id == workflow
                && !r.status.is_terminal()
                && r.pr_head_dedup_key.as_ref().is_some_and(|k| k.starts_with(prefix))
        };
        Ok(self.0.lock().unwrap().iter().find(active).cloned())
    }
    async fn find_latest_by_dedup_prefix(&self, workflow: &str, prefix: &str) -> Result<Option<Run>> {
        let wanted =
            |r: &&Run| r.graph_id == workflow && r.pr_head_dedup_key.as_ref().is_some_and(|k| k.starts_with(prefix));
        Ok(self.0.lock().unwrap().iter().filter(wanted).max_by_key(|run| run.created_at).cloned())
    }
    async fn create(&self, run: &Run) -> Result<()> {
        self.0.lock().unwrap().push(run.clone());
        Ok(())
    }
    async fn update_changed(&self, _: &Run, _: &Run) -> Result<()> {
        unused()
    }
    async fn patch(&self, _: &str, _: Object) -> Result<()> {
        unused()
    }
    async fn delete(&self, _: &str) -> Result<bool> {
        unused()
    }
    async fn groups(&self, _: &RunFilter) -> Result<(Vec<RunGroup>, u64)> {
        unused()
    }
    async fn transition(&self, _: &str, _: &[RunStatus], _: RunStatus) -> Result<Option<Run>> {
        unused()
    }
    async fn claim(&self, _: &str, _: &str, _: Duration, _: bool) -> Result<Option<Run>> {
        unused()
    }
    async fn renew(&self, _: &str, _: &str, _: u64, _: Duration) -> Result<bool> {
        unused()
    }
    async fn release(&self, _: &str, _: &str, _: u64, _: bool) -> Result<bool> {
        unused()
    }
    async fn abandoned(&self, _: DateTime<Utc>, _: u32) -> Result<Vec<Run>> {
        unused()
    }
    async fn count_recovery(&self, _: &str) -> Result<u32> {
        unused()
    }
    async fn add_workspace(&self, _: &str, _: &RunnerWorkspace) -> Result<()> {
        unused()
    }
    async fn remove_workspaces(&self, _: &str, _: &[(String, String)]) -> Result<()> {
        unused()
    }
    async fn prune(&self, _: &str, _: u32) -> Result<Vec<String>> {
        unused()
    }
}
