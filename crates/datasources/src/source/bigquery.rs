use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{stream, StreamExt};
use reqwest::Method;

use carrier_core::{json, Error, Result, Value};
use carrier_net::gcp::CLOUD_PLATFORM;
use carrier_net::HttpClient;

use super::{Call, Cut, Fetched, SourceAdapter};
use crate::credentials::Credentials;
use crate::sql;
use crate::traffic::Traffic;

const DEFAULT_MAX_BYTES_BILLED: u64 = 20 * 1024 * 1024 * 1024;
const DEFAULT_MAX_ROWS: u64 = 50_000;
const PAGE_ROWS: u64 = 10_000;
/// How long one poll waits for the job on the server side.
const POLL_MS: u64 = 10_000;

/// Read-only SQL over BigQuery's REST API.
///
/// Three guards, the last two of which hold whatever the text looks like: a
/// check of the statement, BigQuery's own verdict from a dry run that it is a
/// `SELECT` within the byte cap, and that cap again on the real job.
pub(super) struct BigQuery {
    client: HttpClient,
    credentials: Arc<Credentials>,
    endpoint: String,
}

fn cap(stated: Option<i64>, default: u64) -> u64 {
    stated.and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0).unwrap_or(default)
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

/// BigQuery sends 64-bit integers as strings.
fn integer(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// One project's jobs endpoint, for one operation.
#[derive(Clone)]
struct Session {
    client: HttpClient,
    credentials: Arc<Credentials>,
    endpoint: String,
    project: String,
    operation: String,
    traffic: Arc<Traffic>,
}

impl Session {
    async fn call(&self, method: Method, path: &str, query: &[(&str, String)], body: Option<Value>) -> Result<Value> {
        let failed = |why: String| Error::Upstream(format!("bigquery operation '{}' failed: {why}", self.operation));
        let tokens = self.credentials.google().own.as_ref().ok_or_else(|| {
            Error::Unavailable(
                "bigquery data sources need Google credentials on this backend; none are configured".into(),
            )
        })?;
        let token = tokens.token(&[CLOUD_PLATFORM]).await?;
        let url = format!("{}/projects/{}/{path}", self.endpoint, self.project);
        let mut request =
            self.client.request(method, &url).bearer_auth(token).query(query).timeout(Duration::from_secs(60));
        if let Some(body) = body {
            request = request.json(&body);
        }
        // Only queries are run here.
        self.traffic.sent(0, false);
        let response = self.client.send(request).await.map_err(|e| match e {
            Error::Unavailable(why) => {
                Error::Unavailable(format!("bigquery operation '{}' failed: {why}", self.operation))
            }
            other => other,
        })?;
        let status = response.status();
        let body = response.bytes().await.unwrap_or_default();
        self.traffic.received(body.len());
        let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
        match text(&answer, "/error/message").or_else(|| text(&answer, "/status/errorResult/message")) {
            Some(message) => Err(failed(message.to_owned())),
            None if !status.is_success() => Err(failed(format!("HTTP {status}"))),
            None => Ok(answer),
        }
    }

    async fn insert(&self, configuration: Value, location: &str) -> Result<Value> {
        let mut job = json!({ "configuration": configuration });
        if !location.is_empty() {
            job["jobReference"] = json!({ "projectId": self.project, "location": location });
        }
        self.call(Method::POST, "jobs", &[], Some(job)).await
    }

    /// The next page of a job's rows, waiting until the job is done.
    async fn page(&self, job: &str, location: &str, max: u64, token: Option<&str>) -> Result<Value> {
        let mut query = vec![
            ("maxResults", max.to_string()),
            ("timeoutMs", POLL_MS.to_string()),
            ("formatOptions.useInt64Timestamp", "true".to_owned()),
        ];
        if !location.is_empty() {
            query.push(("location", location.to_owned()));
        }
        query.extend(token.map(|t| ("pageToken", t.to_owned())));
        let path = format!("queries/{job}");
        loop {
            let answer = self.call(Method::GET, &path, &query, None).await?;
            if answer.get("jobComplete").and_then(Value::as_bool).unwrap_or(true) {
                return Ok(answer);
            }
        }
    }
}

struct Rows {
    session: Session,
    job: String,
    location: String,
    ready: VecDeque<Value>,
    token: Option<String>,
    started: bool,
    sent: u64,
    limit: Option<u64>,
    max_rows: u64,
}

impl Rows {
    /// A limit ends the read quietly. Passing `max_rows` is an error: a short
    /// aggregate looks exactly like a real one once it is in a report.
    async fn next(&mut self) -> Result<Option<Value>> {
        if self.limit.is_some_and(|limit| self.sent >= limit) {
            return Ok(None);
        }
        while self.ready.is_empty() {
            if self.started && self.token.is_none() {
                return Ok(None);
            }
            let wanted = self.limit.map_or(PAGE_ROWS, |limit| (limit - self.sent).min(PAGE_ROWS));
            let page = self.session.page(&self.job, &self.location, wanted, self.token.as_deref()).await?;
            self.started = true;
            self.token = text(&page, "/pageToken").filter(|t| !t.is_empty()).map(str::to_owned);
            let fields = page.pointer("/schema/fields").and_then(Value::as_array).cloned().unwrap_or_default();
            let rows = page.get("rows").and_then(Value::as_array).into_iter().flatten();
            self.ready.extend(rows.map(|row| sql::record(&fields, row)));
        }
        if self.sent >= self.max_rows {
            return Err(Error::Invalid(format!(
                "query returned more than {} rows. Aggregate in SQL rather than returning raw rows, or raise max_rows \
                 on the data source.",
                self.max_rows
            )));
        }
        self.sent += 1;
        Ok(self.ready.pop_front())
    }
}

impl BigQuery {
    pub fn new(client: HttpClient, credentials: Arc<Credentials>) -> Self {
        Self { client, credentials, endpoint: "https://bigquery.googleapis.com/bigquery/v2".into() }
    }

    pub fn set_endpoint(&mut self, endpoint: &str) {
        endpoint.trim_end_matches('/').clone_into(&mut self.endpoint);
    }

    /// BigQuery's verdict on the statement, before a byte is billed.
    fn check_plan(op: &str, plan: &Value, max_bytes: u64) -> Result<()> {
        let statement = text(plan, "/statistics/query/statementType");
        if statement != Some("SELECT") {
            return Err(Error::Invalid(format!(
                "operation '{op}' is a {} statement, not a SELECT. bigquery data sources are read-only.",
                statement.unwrap_or("unknown")
            )));
        }
        let scan =
            plan.pointer("/statistics/query/totalBytesProcessed").or(plan.pointer("/statistics/totalBytesProcessed"));
        match integer(scan) {
            Some(bytes) if bytes > max_bytes => {
                let gib = |bytes: u64| bytes as f64 / f64::from(1 << 30);
                Err(Error::Invalid(format!(
                    "operation '{op}' would scan {:.1} GiB, over the source's cap of {:.1} GiB. Narrow the query (the \
                     tables are month-partitioned -- filter on the partition column) or raise maximum_bytes_billed on \
                     the data source.",
                    gib(bytes),
                    gib(max_bytes)
                )))
            }
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl SourceAdapter for BigQuery {
    async fn fetch(&self, call: Arc<Call>) -> Result<Fetched> {
        let (source, op) = (&call.source, &call.op);
        let statement = op.sql.as_deref().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
            Error::Invalid(format!("operation '{}' of bigquery source '{}' has no sql.", op.name, source.id))
        })?;
        sql::check_reads(statement, &op.name)?;
        let parameters = sql::bind(op, &call.scope)?;

        let spec = source.bigquery.as_ref();
        let max_bytes = cap(spec.map(|s| s.maximum_bytes_billed), DEFAULT_MAX_BYTES_BILLED);
        let max_rows = cap(spec.map(|s| s.max_rows), DEFAULT_MAX_ROWS);
        let location = spec.map(|s| s.location.clone()).unwrap_or_default();
        let stated = spec.map(|s| s.project_id.clone()).filter(|p| !p.is_empty());
        let project = stated.or_else(|| self.credentials.google().project.clone()).ok_or_else(|| {
            Error::Invalid(format!(
                "bigquery source '{}' names no project_id and this backend has no default project",
                source.id
            ))
        })?;
        let session = Session {
            client: self.client.clone(),
            credentials: Arc::clone(&self.credentials),
            endpoint: self.endpoint.clone(),
            project,
            operation: op.name.clone(),
            traffic: Arc::clone(&call.traffic),
        };

        let mut query = json!({
            "query": statement, "useLegacySql": false, "parameterMode": "NAMED", "queryParameters": parameters,
            "useQueryCache": false,
        });
        let plan = session.insert(json!({ "dryRun": true, "query": query }), &location).await?;
        Self::check_plan(&op.name, &plan, max_bytes)?;

        if let Some(query) = query.as_object_mut() {
            query.remove("useQueryCache");
            query.insert("maximumBytesBilled".into(), json!(max_bytes.to_string()));
            query.insert("priority".into(), json!("INTERACTIVE"));
        }
        let job = session.insert(json!({ "query": query }), &location).await?;
        let id = text(&job, "/jobReference/jobId").ok_or_else(|| {
            Error::Upstream(format!("bigquery operation '{}' failed: BigQuery returned no job id", op.name))
        })?;
        let rows = Rows {
            job: id.to_owned(),
            location: text(&job, "/jobReference/location").unwrap_or(&location).to_owned(),
            session,
            ready: VecDeque::new(),
            token: None,
            started: false,
            sent: 0,
            limit: call.limit,
            max_rows,
        };
        let records = stream::try_unfold(rows, |mut rows| async move { Ok(rows.next().await?.map(|row| (row, rows))) });
        Ok(Fetched::Records { records: records.boxed(), cut: Cut::default() })
    }

    fn target(&self, call: &Call) -> Result<String> {
        Ok(format!("SELECT {} ({})", call.source.id, call.op.name))
    }
}

#[cfg(test)]
#[path = "bigquery_tests.rs"]
mod tests;
