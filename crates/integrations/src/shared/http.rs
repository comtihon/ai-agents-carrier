//! Calls to JSON APIs, with failures that keep the HTTP status.

use std::time::Duration;

use carrier_core::{Error, Value};
use carrier_net::mask::mask_text;
use carrier_net::HttpClient;
use futures::StreamExt;
use reqwest::{RequestBuilder, Response};
use serde::Serialize;
use url::Url;

use super::json::cut;

/// Largest answer read from an API.
const MAX_BODY: usize = 32 << 20;

/// A failed call. The text is safe to show: no URL, no credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct ApiError {
    /// The HTTP status of a refusal; `None` when there was no answer, or the
    /// call was never made.
    pub status: Option<u16>,
    /// What it is to the caller of carrier.
    pub error: Error,
    /// How long the service wants to be left alone, when it said so.
    pub wait: Option<Duration>,
}

impl ApiError {
    /// The service answered with an error status. Rate limits and server
    /// errors are worth another try.
    pub fn refused(status: u16, message: String) -> Self {
        let error = if status == 429 || status >= 500 { Error::Unavailable(message) } else { Error::Upstream(message) };
        Self { status: Some(status), error, wait: None }
    }

    /// The service counted too many requests. Whatever status it gave, this is
    /// 429: some use 403, which says elsewhere that a permission is missing.
    pub fn limited(wait: Duration, message: String) -> Self {
        Self { status: Some(429), error: Error::Unavailable(message), wait: Some(wait) }
    }

    /// Whether the service answered with `status`.
    pub fn is(&self, status: u16) -> bool {
        self.status == Some(status)
    }
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self { status: None, error, wait: None }
    }
}

impl From<ApiError> for Error {
    fn from(error: ApiError) -> Self {
        error.error
    }
}

/// The result of a call to an external API.
pub type ApiResult<T> = Result<T, ApiError>;

/// A complete HTTP answer.
#[derive(Debug, Clone)]
pub struct Reply {
    /// HTTP status.
    pub status: u16,
    /// `Retry-After`, when the server gave seconds.
    pub retry_after: Option<Duration>,
    /// When requests count anew, in seconds since 1970, if none is left until
    /// then (`X-RateLimit-Remaining` and `X-RateLimit-Reset`).
    pub exhausted_until: Option<i64>,
    /// Of a list in pages: the number of the last one, when that is a later one
    /// (`Link`).
    pub last_page: Option<usize>,
    /// The whole body.
    pub body: Vec<u8>,
}

impl Reply {
    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The body as JSON; `Null` when it is empty or not JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }

    /// The start of the body, credentials masked.
    pub fn excerpt(&self, limit: usize) -> String {
        mask_text(&cut(&String::from_utf8_lossy(&self.body), limit))
    }
}

/// Send `request` and read the whole answer. `Err` only without an answer.
pub async fn exchange(http: &HttpClient, request: RequestBuilder, timeout: Duration) -> Result<Reply, Error> {
    read_reply(http.send(request.timeout(timeout)).await?).await
}

/// Read the rest of `response`.
pub async fn read_reply(response: Response) -> Result<Reply, Error> {
    let status = response.status().as_u16();
    let number = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()?.trim().parse::<u32>().ok());
    let retry_after = number("retry-after").map(|seconds| Duration::from_secs(seconds.into()));
    let is_exhausted = number("x-ratelimit-remaining") == Some(0);
    let exhausted_until = number("x-ratelimit-reset").filter(|_| is_exhausted).map(i64::from);
    let last_page = response.headers().get("link").and_then(|link| last_page(link.to_str().ok()?));
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| {
            let why = if e.is_timeout() { "timed out" } else { "connection lost" };
            Error::Unavailable(format!("reading the answer failed: {why}"))
        })?;
        if body.len() + chunk.len() > MAX_BODY {
            return Err(Error::Upstream(format!("the answer is larger than {} MiB", MAX_BODY >> 20)));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Reply { status, retry_after, exhausted_until, last_page, body })
}

/// From a `Link` header such as `<https://…?page=2>; rel="next", <…>; rel="last"`.
fn last_page(link: &str) -> Option<usize> {
    let last = link.split(',').find(|part| part.contains("rel=\"last\""))?;
    let (url, _) = last.split_once('<')?.1.split_once('>')?;
    let url = Url::parse(url).ok()?;
    let (_, page) = url.query_pairs().find(|(name, _)| name == "page")?;
    page.parse().ok()
}

/// Prefix the text of `error`, keeping its kind.
pub fn context(what: &str, error: Error) -> Error {
    let message = format!("{what}: {error}");
    match error {
        Error::Forbidden(_) => Error::Forbidden(message),
        Error::Unavailable(_) => Error::Unavailable(message),
        Error::Exhausted(_) => Error::Exhausted(message),
        Error::Invalid(_) => Error::Invalid(message),
        Error::NotFound(_) => Error::NotFound(message),
        _ => Error::Upstream(message),
    }
}

/// Whether an integration can be reached, as its settings page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The verdict.
    pub status: Health,
    /// Why, or a hint; never a secret.
    pub detail: Option<String>,
}

/// Verdict of a connection test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    /// Nothing is set up.
    NotConfigured,
    /// Set up, but it does not work.
    Unavailable,
    /// It works.
    Ok,
}

impl Status {
    /// Nothing is set up.
    pub fn not_configured() -> Self {
        Self { status: Health::NotConfigured, detail: None }
    }

    /// It does not work because of `why`.
    pub fn unavailable(why: impl ToString) -> Self {
        Self { status: Health::Unavailable, detail: Some(cut(&why.to_string(), 200)) }
    }

    /// It works.
    pub fn ok(detail: Option<String>) -> Self {
        Self { status: Health::Ok, detail }
    }
}
