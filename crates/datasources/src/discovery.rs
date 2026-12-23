//! Reaching an API that is being registered.

use std::time::Duration;

use reqwest::header::LOCATION;
use reqwest::{Method, Response};
use serde::Serialize;
use url::Url;

use carrier_core::{json, Error, Result, Value};
use carrier_net::HttpClient;

use crate::credentials::{Attached, Credentials};
use crate::model::{DataSourceAuth, SourceKind};
use crate::source::user_agent;
use crate::spec::{self, Specification, INTROSPECTION_QUERY};

const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const SCHEMA_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REDIRECTS: usize = 5;
/// A specification is text; more than this is something else.
pub const MAX_SPEC_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UrlStatus {
    Ok,
    Unauthorized,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    Ok,
    Failed,
    Skipped,
}

/// What a probe found. An API that does not answer is a result, not an error.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Probe {
    pub url_status: UrlStatus,
    pub auth_status: AuthStatus,
    pub error: Option<String>,
    /// The schema of a GraphQL endpoint. An HTTP API is never searched for
    /// one: guessed locations gave wrong documents.
    pub discovered: Option<Specification>,
}

struct Request<'a> {
    client: &'a HttpClient,
    attached: Attached,
    timeout: Duration,
}

impl Request<'_> {
    async fn send(&self, method: Method, url: &str, body: Option<Value>, with_credential: bool) -> Result<Response> {
        let mut request = self.client.request(method, url).header("User-Agent", user_agent()).timeout(self.timeout);
        if with_credential {
            if let Some((name, value)) = &self.attached.header {
                request = request.header(name, value);
            }
            if let Some(query) = &self.attached.query {
                request = request.query(&[query]);
            }
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        self.client.send(request).await
    }

    /// Follow redirects, leaving the credential behind when the origin changes.
    async fn get(&self, url: &str) -> Result<Response> {
        let start = Url::parse(url).map_err(|e| Error::Invalid(format!("invalid URL: {e}")))?;
        let mut at = start.clone();
        for _ in 0..=MAX_REDIRECTS {
            let response = self.send(Method::GET, at.as_str(), None, at.origin() == start.origin()).await?;
            let target = response.headers().get(LOCATION).filter(|_| response.status().is_redirection());
            match target.and_then(|l| l.to_str().ok()).and_then(|l| at.join(l).ok()) {
                Some(next) => at = next,
                None => return Ok(response),
            }
        }
        Err(Error::Upstream(format!("more than {MAX_REDIRECTS} redirects")))
    }

    async fn introspect(&self, url: &str, limit: usize, mutations: bool) -> Option<Specification> {
        let body = json!({ "query": INTROSPECTION_QUERY });
        let response = self.send(Method::POST, url, Some(body), true).await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let answer = serde_json::from_slice(&capped(response).await.ok()?).ok()?;
        spec::from_introspection(&answer, url, limit, mutations)
    }
}

async fn capped(mut response: Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| Error::Upstream(e.without_url().to_string()))? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_SPEC_BYTES {
            return Err(Error::Invalid(format!("Schema document is larger than {} MB", MAX_SPEC_BYTES / 1024 / 1024)));
        }
    }
    Ok(body)
}

/// Check that an API answers and takes the credential.
pub(crate) async fn probe(
    client: &HttpClient,
    credentials: &Credentials,
    base_url: &str,
    kind: SourceKind,
    auth: &DataSourceAuth,
) -> Probe {
    let anonymous = matches!(auth, DataSourceAuth::None);
    let mut result = Probe {
        url_status: UrlStatus::Unreachable,
        auth_status: if anonymous { AuthStatus::Skipped } else { AuthStatus::Failed },
        error: None,
        discovered: None,
    };
    // A credential of ours that cannot be had says nothing about the API, so
    // it is still tried, without one.
    let (attached, auth_error) = match credentials.attach(auth, base_url).await {
        Ok(attached) => (attached, None),
        Err(error) => (Attached::default(), Some(format!("Could not resolve credentials: {error}"))),
    };
    let request = Request { client, attached, timeout: PROBE_TIMEOUT };
    let status = match request.get(base_url).await {
        Ok(response) => response.status().as_u16(),
        Err(error) => {
            result.error = Some(format!("Server not reachable: {error}"));
            return result;
        }
    };
    if matches!(status, 401 | 403) {
        result.url_status = UrlStatus::Unauthorized;
        let rejected = if anonymous {
            "Server requires authentication".into()
        } else {
            format!("Credentials rejected ({status})")
        };
        result.error = Some(auth_error.unwrap_or(rejected));
        return result;
    }
    result.url_status = UrlStatus::Ok;
    if auth_error.is_none() && !anonymous {
        result.auth_status = AuthStatus::Ok;
    }
    result.error = auth_error;
    if kind == SourceKind::Graphql {
        let nested = format!("{}/graphql", base_url.trim_end_matches('/'));
        for url in [base_url, &nested] {
            result.discovered = request.introspect(url, spec::MAX_DISCOVERED, false).await;
            if result.discovered.is_some() {
                break;
            }
        }
    }
    result
}

/// Read a specification from `url`. For a GraphQL source the URL is asked as
/// an endpoint first and only then downloaded as a file.
pub(crate) async fn fetch_schema(
    client: &HttpClient,
    credentials: &Credentials,
    url: &str,
    kind: SourceKind,
    auth: &DataSourceAuth,
) -> Result<Specification> {
    let attached = credentials
        .attach(auth, url)
        .await
        .map_err(|e| Error::Invalid(format!("Could not resolve credentials: {e}")))?;
    let request = Request { client, attached, timeout: SCHEMA_TIMEOUT };
    if kind == SourceKind::Graphql {
        if let Some(found) = request.introspect(url, spec::MAX_IMPORTED, true).await {
            return Ok(found);
        }
    }
    let response = request.get(url).await.map_err(|e| Error::Invalid(format!("Could not fetch the schema: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        let why = if matches!(status.as_u16(), 401 | 403) { "authentication required" } else { "request failed" };
        return Err(Error::Invalid(format!("Schema URL returned HTTP {} ({why})", status.as_u16())));
    }
    spec::parse(&capped(response).await?, url, spec::MAX_IMPORTED)
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
