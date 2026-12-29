//! Runs operations of data sources.
//!
//! A call first resolves the operations its templates refer to, level by
//! level. Results are written to the stream store record by record and passed
//! on as references, so memory does not depend on their size.

mod cache;
mod plan;
mod preview;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{try_join_all, BoxFuture};
use futures::{stream, FutureExt, StreamExt, TryStreamExt};

use carrier_core::model::{DataRef, DataShape};
use carrier_core::ports::{DataStreams, NoUsageLog, RecordStream, ScriptRunner, StreamOrigin, UsageLog};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::HttpClient;

use self::cache::Cache;
use self::plan::Plan;
use crate::compute::ComputePolicy;
use crate::credentials::Credentials;
use crate::jmes::search;
use crate::model::{DataSourceDefinition, OperationDefinition};
use crate::params;
use crate::records::{iterate, load};
use crate::source::{Adapters, Call, Cut, Fetched};
use crate::template::{references, Reference, Scope, PARAMS};
use crate::traffic::{self, Purpose, Traffic};

/// Calls in flight when an operation runs once per upstream record.
const FAN_OUT: usize = 5;

/// Largest upstream document a template may refer to. Its values end up in a
/// URL or a query, so anything bigger is a mistake in the definition.
const DOCUMENT_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// What a call returns.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// A stored result.
    Stream(DataRef),
    /// A sheet binding's result: one small value computed here.
    Value(Value),
}

impl Output {
    /// The form that goes into run state.
    pub fn into_state(self) -> Value {
        match self {
            Self::Stream(reference) => reference.to_state(),
            Self::Value(value) => value,
        }
    }
}

enum Resolved {
    Document(Value),
    Stream(DataRef),
}

struct Inner {
    adapters: Adapters,
    streams: Arc<dyn DataStreams>,
    scripts: Arc<dyn ScriptRunner>,
    compute: ComputePolicy,
    cache: Cache,
    usage: Arc<dyn UsageLog>,
}

/// Executes operations; cheap to clone.
#[derive(Clone)]
pub struct Executor(Arc<Inner>, Purpose);

/// Inputs and upstream results of one call.
struct Run<'a> {
    source: &'a Arc<DataSourceDefinition>,
    scope: Scope,
    /// Upstream lists: an operation that refers to one runs once per record.
    lists: BTreeMap<String, DataRef>,
    traffic: Arc<Traffic>,
}

/// The upstream list an operation runs over.
struct FanOut {
    /// Reference that names the element in the result.
    by: Reference,
    over: DataRef,
}

impl Run<'_> {
    fn fan_out(&self, op: &OperationDefinition) -> Result<Option<FanOut>> {
        let mut found: Option<FanOut> = None;
        // References are sorted, so the first path of the list names the element.
        for reference in references(op) {
            let Some(over) = self.lists.get(&reference.head).filter(|_| reference.head != PARAMS) else { continue };
            match &found {
                None => found = Some(FanOut { by: reference, over: over.clone() }),
                Some(first) if first.by.head != reference.head => {
                    return Err(Error::Invalid(format!(
                        "Operation '{}' binds more than one array upstream ({}, {}); only one fan-out source is supported",
                        op.name, first.by.head, reference.head
                    )));
                }
                Some(_) => {}
            }
        }
        Ok(found)
    }

    fn call(&self, op: &OperationDefinition, element: Option<(&str, &Value)>, limit: Option<u64>) -> Arc<Call> {
        let mut scope = self.scope.clone();
        if let Some((head, element)) = element {
            scope.upstream.insert(head.to_owned(), element.clone());
        }
        let traffic = Arc::clone(&self.traffic);
        Arc::new(Call { source: Arc::clone(self.source), op: op.clone(), scope, limit, traffic })
    }
}

impl Executor {
    /// `scripts` runs generated sheet transforms, within `compute`.
    pub fn new(
        client: HttpClient,
        credentials: Arc<Credentials>,
        streams: Arc<dyn DataStreams>,
        scripts: Arc<dyn ScriptRunner>,
        compute: ComputePolicy,
    ) -> Self {
        let adapters = Adapters::new(client, credentials);
        let usage = Arc::new(NoUsageLog);
        Self(
            Arc::new(Inner { adapters, streams, scripts, compute, cache: Cache::default(), usage }),
            Purpose::default(),
        )
    }

    /// Tell `usage` what goes to and comes from the sources. Only before the
    /// executor is shared; a clone keeps the old one.
    #[must_use]
    pub fn counted_by(mut self, usage: Arc<dyn UsageLog>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.usage = usage;
        }
        self
    }

    /// The same, working for a workflow.
    pub(crate) fn for_workflow(&self, workflow_id: &str) -> Self {
        let workflow_id = Some(workflow_id.to_owned()).filter(|id| !id.is_empty());
        Self(Arc::clone(&self.0), Purpose { workflow_id })
    }

    /// Talk to another BigQuery endpoint (an emulator). Only before the
    /// executor is shared; a clone keeps the old one.
    #[must_use]
    pub fn with_bigquery_endpoint(mut self, endpoint: &str) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.adapters.set_bigquery_endpoint(endpoint);
        }
        self
    }

    pub(crate) fn scripts(&self) -> &Arc<dyn ScriptRunner> {
        &self.0.scripts
    }

    pub(crate) fn compute_policy(&self) -> &ComputePolicy {
        &self.0.compute
    }

    /// Run an operation. `limit` caps the records collected; without one the
    /// pages are walked until the API has no more.
    pub fn execute<'a>(
        &'a self,
        source: &'a Arc<DataSourceDefinition>,
        operation: &'a str,
        params: Object,
        limit: Option<u64>,
    ) -> BoxFuture<'a, Result<Output>> {
        // Boxed because a sheet binding calls back into this for its requests.
        async move {
            if let Some(binding) = source.binding(operation) {
                return Ok(Output::Value(crate::sheets::run(self, source, binding, params).await?));
            }
            let traffic = Arc::new(Traffic::default());
            let done = self.fetch(source, operation, params, limit, &traffic).await;
            traffic::report(&self.0.usage, &traffic, &source.id, &self.1, done.is_err()).await;
            done.map(Output::Stream)
        }
        .boxed()
    }

    async fn fetch(
        &self,
        source: &Arc<DataSourceDefinition>,
        operation: &str,
        params: Object,
        limit: Option<u64>,
        traffic: &Arc<Traffic>,
    ) -> Result<DataRef> {
        let plan = Plan::new(source, operation)?;
        let scope = Scope::new(params::prepare(&plan.operations(), params)?);
        let mut run = Run { source, scope, lists: BTreeMap::new(), traffic: Arc::clone(traffic) };
        let limit = limit.filter(|limit| *limit > 0);
        self.resolve_upstream(&plan, &mut run).await?;
        match self.run(&run, plan::find(source, operation)?, limit, true).await? {
            Resolved::Stream(reference) => Ok(reference),
            Resolved::Document(document) => self.store(source, operation, Fetched::Document(document)).await,
        }
    }

    /// Run an operation and load its records, refusing past `max_bytes`.
    pub async fn execute_value(
        &self,
        source: &Arc<DataSourceDefinition>,
        operation: &str,
        params: Object,
        limit: Option<u64>,
        max_bytes: Option<u64>,
    ) -> Result<Value> {
        match self.execute(source, operation, params, limit).await? {
            Output::Stream(reference) => self.load(&reference, max_bytes).await,
            Output::Value(value) => Ok(value),
        }
    }

    /// Load a stored result.
    pub async fn load(&self, reference: &DataRef, max_bytes: Option<u64>) -> Result<Value> {
        load(&*self.0.streams, reference, max_bytes).await
    }

    /// Store of results.
    pub fn streams(&self) -> &Arc<dyn DataStreams> {
        &self.0.streams
    }

    /// Run every level before the target's. Results are kept for templates, so
    /// an operation two others refer to runs once.
    async fn resolve_upstream(&self, plan: &Plan<'_>, run: &mut Run<'_>) -> Result<()> {
        let upstream = plan.levels.len().saturating_sub(1);
        for level in &plan.levels[..upstream] {
            let results = try_join_all(level.iter().map(|op| self.run(run, op, None, false))).await?;
            for (op, result) in level.iter().zip(results) {
                match result {
                    Resolved::Document(document) => {
                        run.scope.upstream.insert(op.name.clone(), document);
                    }
                    Resolved::Stream(reference) => {
                        run.lists.insert(op.name.clone(), reference);
                    }
                }
            }
        }
        Ok(())
    }

    async fn run(&self, run: &Run<'_>, op: &OperationDefinition, limit: Option<u64>, target: bool) -> Result<Resolved> {
        let Some(fan) = run.fan_out(op)? else {
            return self.invoke(run.call(op, None, limit), target).await;
        };
        let elements = iterate(&*self.0.streams, &fan.over).await?;
        // Every element gets its own request; the records are read from the
        // store as fast as the requests finish.
        let calls = elements.map_ok({
            let (executor, by, op) = (self.clone(), fan.by.clone(), op.clone());
            let base = Arc::new((Arc::clone(run.source), run.scope.clone(), Arc::clone(&run.traffic)));
            move |element| {
                let (executor, by, op, base) = (executor.clone(), by.clone(), op.clone(), Arc::clone(&base));
                async move {
                    let mut scope = base.1.clone();
                    let name = by.leaf().to_owned();
                    let identity = search(&by.path, &element);
                    scope.upstream.insert(by.head, element);
                    let traffic = Arc::clone(&base.2);
                    let call = Call { source: Arc::clone(&base.0), op, scope, limit: None, traffic };
                    let result = match executor.invoke(Arc::new(call), false).await? {
                        Resolved::Document(document) => document,
                        Resolved::Stream(reference) => reference.to_state(),
                    };
                    Ok(json!({ name: identity, "result": result }))
                }
            }
        });
        let mut records: RecordStream = calls.try_buffered(FAN_OUT).boxed();
        if let Some(limit) = limit {
            records = records.take(usize::try_from(limit).unwrap_or(usize::MAX)).boxed();
        }
        let fetched = Fetched::Records { records, cut: Cut::default() };
        Ok(Resolved::Stream(self.store(run.source, &op.name, fetched).await?))
    }

    /// One call, through the cache. A document that is only an input of the
    /// next operation is not stored.
    async fn invoke(&self, call: Arc<Call>, target: bool) -> Result<Resolved> {
        let source = &call.source;
        let ttl = u64::try_from(source.cache.ttl_seconds).ok().filter(|ttl| *ttl > 0).map(Duration::from_secs);
        let key = ttl.map(|ttl| (cache::key(&call), ttl));
        if let Some((key, _)) = &key {
            if let Some(reference) = self.0.cache.get(key) {
                // Streams are swept: a live entry does not prove a live result.
                match self.0.streams.read(&reference).await {
                    Err(Error::NotFound(_)) => self.0.cache.forget(key),
                    _ => return self.resolved(reference, target).await,
                }
            }
        }
        let fetched = self.0.adapters.of(source).fetch(Arc::clone(&call)).await?;
        let fetched = match fetched {
            Fetched::Document(document) if !target && key.is_none() => {
                check_document(source, &call.op.name, &document, Some(DOCUMENT_MAX_BYTES))?;
                return Ok(Resolved::Document(document));
            }
            fetched => fetched,
        };
        let reference = self.store(source, &call.op.name, fetched).await?;
        if let Some((key, ttl)) = key {
            self.0.cache.put(key, reference.clone(), ttl);
        }
        self.resolved(reference, target).await
    }

    async fn resolved(&self, reference: DataRef, target: bool) -> Result<Resolved> {
        if target || reference.shape == DataShape::List {
            return Ok(Resolved::Stream(reference));
        }
        Ok(Resolved::Document(self.load(&reference, Some(DOCUMENT_MAX_BYTES)).await?))
    }

    async fn store(&self, source: &DataSourceDefinition, operation: &str, fetched: Fetched) -> Result<DataRef> {
        let origin = |shape| StreamOrigin {
            source_id: source.id.clone(),
            operation: operation.to_owned(),
            shape,
            // A source that switched its ceiling off means it.
            max_bytes: Some(source.byte_limit().unwrap_or(u64::MAX)),
        };
        let reference = match fetched {
            Fetched::Document(document) => {
                check_document(source, operation, &document, source.byte_limit())?;
                let one = stream::once(async { Ok(document) }).boxed();
                self.0.streams.write(origin(DataShape::Value), one).await?
            }
            Fetched::Records { records, cut } => {
                let mut reference = self.0.streams.write(origin(DataShape::List), records).await?;
                reference.truncated |= cut.is_marked();
                reference
            }
        };
        tracing::info!(
            source = %source.id, operation, items = reference.items, bytes = reference.bytes,
            truncated = reference.truncated, stream = %reference.id, "data source result stored"
        );
        Ok(reference)
    }
}

/// Half a document is no document, so one over the limit is an error.
fn check_document(source: &DataSourceDefinition, operation: &str, document: &Value, max: Option<u64>) -> Result<()> {
    let Some(max) = max else { return Ok(()) };
    let size = serde_json::to_vec(document).map_or(0, |text| text.len() as u64);
    if size <= max {
        return Ok(());
    }
    Err(Error::Invalid(format!(
        "data source '{}' operation '{operation}': single response is {size} bytes, over max_result_bytes ({max}). A \
         single document cannot be truncated -- narrow the request.",
        source.id
    )))
}

#[cfg(test)]
mod tests;
