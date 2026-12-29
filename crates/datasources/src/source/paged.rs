use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{stream, StreamExt, TryStreamExt};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, USER_AGENT};

use carrier_core::{json, Error, Result, Value};
use carrier_net::binding::same_origin;
use carrier_net::HttpClient;

use super::{user_agent, Call, Cut, Fetched, SourceAdapter};
use crate::credentials::{stored_auth, Credentials};
use crate::jmes::search;
use crate::model::{DataSourceAuth, DataSourceDefinition};
use crate::paginate::{pager, Pager};
use crate::response::{check_schema, read, RequestError};
use crate::risk::operation_writes;

/// Arguments the pipeline adds to a request.
#[derive(Default)]
pub(super) struct Arguments {
    /// Position and page size, by (dotted) argument name.
    pub page: Vec<(String, Value)>,
    /// A credential that travels in the query string.
    pub credential: Option<(String, String)>,
}

/// How one kind of API is asked for one page.
pub(super) trait Protocol: Send + Sync + 'static {
    fn build(&self, client: &HttpClient, call: &Call, arguments: Arguments) -> Result<reqwest::RequestBuilder>;
    fn target(&self, call: &Call) -> Result<String>;
    /// Whether an answer with a success status is one.
    fn check(&self, _call: &Call, _raw: &Value) -> Result<()> {
        Ok(())
    }
}

struct Shared<P> {
    client: HttpClient,
    credentials: Arc<Credentials>,
    protocol: P,
}

/// The pipeline of request-and-response APIs: authenticate, request, retry,
/// walk the pages, extract the records.
pub(super) struct Paged<P>(Arc<Shared<P>>);

impl<P: Protocol> Paged<P> {
    pub fn new(client: HttpClient, credentials: Arc<Credentials>, protocol: P) -> Self {
        Self(Arc::new(Shared { client, credentials, protocol }))
    }
}

/// Headers of a source with the credential on top, whatever its case.
fn headers(source: &DataSourceDefinition, credential: Option<(String, String)>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(user_agent()));
    let given = source.default_headers.iter().map(|(name, value)| (name.clone(), value.clone()));
    for (name, value) in given.chain(credential) {
        let invalid = || Error::Invalid(format!("data source '{}': header '{name}' cannot be sent", source.id));
        let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        headers.insert(key, HeaderValue::from_str(&value).map_err(|_| invalid())?);
    }
    Ok(headers)
}

/// Refuse a request that carries a credential to another server than the one
/// `base_url` names, which is where the credential was checked against. An
/// address like `https:` names none, but does with a path behind it. Also
/// returns the size of its body.
fn on_server(
    source: &DataSourceDefinition,
    request: reqwest::RequestBuilder,
) -> Result<(reqwest::RequestBuilder, usize)> {
    let (client, request) = request.build_split();
    let request = request.map_err(|error| {
        // The cause; the error itself would quote the URL.
        let why = std::error::Error::source(&error).map_or_else(|| "malformed".to_owned(), ToString::to_string);
        Error::Invalid(format!("data source '{}': the request cannot be built: {why}", source.id))
    })?;
    if source.auth == DataSourceAuth::None || same_origin(&source.base_url, request.url().as_str()) {
        let size = request.body().and_then(reqwest::Body::as_bytes).map_or(0, <[u8]>::len);
        return Ok((reqwest::RequestBuilder::from_parts(client, request), size));
    }
    Err(Error::Forbidden(format!(
        "data source '{}' does not send its credential: the request goes to another server than its base_url names",
        source.id
    )))
}

impl<P: Protocol> Shared<P> {
    async fn once(&self, call: &Call, page: &[(String, Value)]) -> Result<Value, RequestError> {
        let source = &call.source;
        let attached = self.credentials.attach(&stored_auth(source), &source.base_url).await?;
        let arguments = Arguments { page: page.to_vec(), credential: attached.query };
        let timeout = Duration::try_from_secs_f64(source.timeout_seconds).unwrap_or(Duration::from_secs(30));
        let request = self.protocol.build(&self.client, call, arguments)?;
        let (request, size) = on_server(source, request)?;
        let request = request.headers(headers(source, attached.header)?).timeout(timeout);
        call.traffic.sent(size, operation_writes(source, &call.op));
        let response = self.client.send(request).await.map_err(|error| match error {
            Error::Unavailable(why) => {
                Error::Unavailable(format!("data source '{}' operation '{}': {why}", source.id, call.op.name))
            }
            other => other,
        })?;
        read(response, source, &call.op, &call.traffic).await
    }

    async fn request(&self, call: &Call, page: &[(String, Value)]) -> Result<Value, RequestError> {
        let policy = call.op.retries.unwrap_or(call.source.retries);
        let attempts = policy.attempts.max(1);
        let mut attempt = 1;
        loop {
            let error = match self.once(call, page).await {
                Err(error) if attempt < attempts && error.is_transient() => error,
                done => return done,
            };
            let doubled = policy.backoff * 2f64.powi(i32::try_from(attempt - 1).unwrap_or(30).min(30));
            let delay = Duration::try_from_secs_f64(doubled).unwrap_or_default();
            tracing::warn!(
                source = %call.source.id, operation = %call.op.name, attempt, attempts, error = %error.error,
                "data source request failed, retrying in {delay:?}"
            );
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }
}

/// One page after mapping.
enum Page {
    Records(Vec<Value>),
    Document(Value),
}

impl Page {
    fn into_records(self) -> Vec<Value> {
        match self {
            Self::Records(records) => records,
            Self::Document(document) => vec![document],
        }
    }
}

struct Walk<P> {
    shared: Arc<Shared<P>>,
    call: Arc<Call>,
    pager: Box<dyn Pager>,
    pages: u64,
    collected: u64,
    done: bool,
    cut: Cut,
}

impl<P: Protocol> Walk<P> {
    /// Position and size of the next page; a small limit asks for a small page.
    fn arguments(&self) -> Vec<(String, Value)> {
        let mut arguments: Vec<_> = self.pager.position().into_iter().collect();
        if let Some((spec, size)) = self.call.op.paginate.as_ref().and_then(|p| Some((p, p.size_param.clone()?))) {
            let page = u64::try_from(spec.page_size).unwrap_or(1).max(1);
            let wanted = self.call.limit.map_or(page, |limit| page.min(limit.saturating_sub(self.collected)).max(1));
            arguments.push((size, json!(wanted)));
        }
        arguments
    }

    /// The part of a response that is the result, `None` when it is all of it.
    fn extract(&self, raw: &Value) -> Result<Option<Value>> {
        let op = &self.call.op;
        if let Some(schema) = &op.response_schema {
            check_schema(op, raw, schema)?;
        }
        if let Some(mapping) = op.mapping.as_deref().filter(|m| !m.is_empty()) {
            return Ok(Some(search(mapping, raw)));
        }
        let items = op.paginate.as_ref().and_then(|p| p.items_path.as_deref()).filter(|p| !p.is_empty());
        Ok(items.filter(|_| raw.is_object()).map(|path| match search(path, raw) {
            Value::Null => json!([]),
            items => items,
        }))
    }

    async fn next(&mut self) -> Result<Option<Page>> {
        if self.done {
            return Ok(None);
        }
        let raw = match self.shared.request(&self.call, &self.arguments()).await {
            Ok(raw) => raw,
            Err(error) if error.status == Some(404) && self.pages > 0 && self.pager.ends_with_not_found() => {
                self.done = true;
                return Ok(None);
            }
            Err(error) => return Err(error.error),
        };
        // After the retries: the server did answer, and a mutation may have run.
        self.shared.protocol.check(&self.call, &raw)?;
        let extracted = self.extract(&raw)?;
        let result = extracted.as_ref().unwrap_or(&raw);
        let items = match result {
            Value::Array(items) => items.len() as u64,
            other => u64::from(carrier_expr::truthy(other)),
        };
        if self.pages == 0 {
            self.log_projection(&raw, result, items);
        }
        self.pages += 1;
        let more = self.pager.advance(&raw, items);
        let page = match extracted.unwrap_or(raw) {
            Value::Array(mut records) => {
                if let Some(limit) = self.call.limit {
                    records.truncate(usize::try_from(limit - self.collected.min(limit)).unwrap_or(usize::MAX));
                }
                Page::Records(records)
            }
            // Past the last page some APIs answer with an empty object.
            _ if items == 0 && self.pages > 1 => Page::Records(Vec::new()),
            document => Page::Document(document),
        };
        self.collected += match &page {
            Page::Records(records) => records.len() as u64,
            Page::Document(_) => 1,
        };
        self.done = !more || self.call.limit.is_some_and(|limit| self.collected >= limit);
        if !self.done {
            self.check_page_limit();
        }
        Ok(Some(page))
    }

    /// A short read that nobody notices is the dangerous case, so it is logged
    /// and marked on the result.
    fn check_page_limit(&mut self) {
        let max = self.call.op.paginate.as_ref().map_or(1, |p| p.max_pages);
        if max > 0 && self.pages >= max.unsigned_abs() {
            self.done = true;
            self.cut.mark();
            tracing::warn!(
                source = %self.call.source.id, operation = %self.call.op.name,
                "stopped at the max_pages limit ({max}): the result is probably incomplete, raise max_pages \
                 (0 = no ceiling) or narrow the query"
            );
        }
    }

    /// With the API's own total the finished size is known after one page.
    fn log_projection(&self, raw: &Value, page: &Value, items: u64) {
        let Some(path) = self.call.op.paginate.as_ref().and_then(|p| p.total_path.as_deref()) else { return };
        let Some(total) = search(path, raw).as_f64().filter(|t| *t >= 1.0) else { return };
        if items == 0 || !page.is_array() {
            return;
        }
        let size = serde_json::to_string(page).map_or(0, |text| text.len());
        let projected = (size as f64 / items as f64 * total) as u64;
        let (source, operation) = (&self.call.source.id, &self.call.op.name);
        tracing::info!(source = %source, operation = %operation, total, projected, "size projected from the first page");
        if self.call.limit.is_none() && self.call.source.byte_limit().is_some_and(|max| projected > max) {
            tracing::warn!(source = %source, operation = %operation, projected, "the read will be cut at max_result_bytes");
        }
    }
}

#[async_trait]
impl<P: Protocol> SourceAdapter for Paged<P> {
    async fn fetch(&self, call: Arc<Call>) -> Result<Fetched> {
        let cut = Cut::default();
        let mut walk = Walk {
            shared: Arc::clone(&self.0),
            pager: pager(call.op.paginate.as_ref()),
            call,
            pages: 0,
            collected: 0,
            done: false,
            cut: cut.clone(),
        };
        // One response that is not a list is a document; several are a list.
        let head = match walk.next().await? {
            Some(Page::Document(document)) => match walk.next().await? {
                None => return Ok(Fetched::Document(document)),
                Some(second) => std::iter::once(document).chain(second.into_records()).collect(),
            },
            Some(Page::Records(records)) => records,
            None => Vec::new(),
        };
        let rest = stream::try_unfold(walk, |mut walk| async move {
            Ok::<_, Error>(walk.next().await?.map(|page| (page.into_records(), walk)))
        });
        let pages = stream::once(async { Ok(head) }).chain(rest);
        let records = pages.map_ok(|records| stream::iter(records.into_iter().map(Ok))).try_flatten().boxed();
        Ok(Fetched::Records { records, cut })
    }

    fn target(&self, call: &Call) -> Result<String> {
        self.0.protocol.target(call)
    }
}
