mod signing;
mod workspaces;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{BlobStore, ByteStream, SignedMethod};
use carrier_core::{json, Error, Result};
use carrier_net::gcp::AccessTokens;
use carrier_net::HttpClient;
use chrono::{DateTime, Utc};
use futures::{stream, StreamExt, TryStreamExt};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, LOCATION, RANGE};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Deserialize;

use super::pin::{self, Pin};
use super::{check_delete_prefix, check_key, check_prefix, gone};

pub use signing::{GcsUrlSigner, SignRequest};
pub use workspaces::GcsWorkspaces;

const ENDPOINT: &str = "https://storage.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";
/// Upload unit, held in memory. Google requires a multiple of 256 KiB.
const PART_BYTES: usize = 8 * 1024 * 1024;
const MAX_ATTEMPTS: u32 = 5;
const PARALLEL_DELETES: usize = 16;
/// Object metadata that marks an object as pinned, known to every carrier
/// version. One entry holds the whole pin, so whoever changes it last decides.
const PIN: &str = "carrier-pinned";

#[derive(Debug, Clone)]
pub struct GcsConfig {
    pub bucket: String,
    /// Folder inside the bucket; empty = its root.
    pub prefix: String,
    /// `https://storage.googleapis.com`, or an emulator.
    pub endpoint: String,
}

impl GcsConfig {
    pub fn new(bucket: impl Into<String>, prefix: &str) -> Self {
        Self { bucket: bucket.into(), prefix: prefix.trim_matches('/').to_owned(), endpoint: ENDPOINT.into() }
    }
}

/// Objects in one Google Cloud Storage bucket, over its JSON API.
#[derive(Clone)]
pub struct GcsBlobStore {
    http: HttpClient,
    tokens: Arc<dyn AccessTokens>,
    config: GcsConfig,
    part_bytes: usize,
    /// Pause before the first repetition; doubles with each.
    backoff: Duration,
    urls: Option<GcsUrlSigner>,
    open_pins: Option<Duration>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    items: Vec<Item>,
    #[serde(rename = "nextPageToken")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Item {
    name: String,
    /// 64-bit integers travel as text.
    size: String,
    updated: DateTime<Utc>,
    #[serde(default)]
    metadata: HashMap<String, String>,
    #[serde(flatten)]
    version: Version,
}

/// Which state of an object was seen: the content and its metadata.
#[derive(Default, Deserialize)]
struct Version {
    generation: Option<String>,
    metageneration: Option<String>,
}

impl Version {
    /// Query parameters that let a request succeed for this state only.
    fn condition(&self) -> Vec<(&'static str, String)> {
        let content = self.generation.iter().map(|g| ("ifGenerationMatch", g.clone()));
        let metadata = self.metageneration.iter().map(|m| ("ifMetagenerationMatch", m.clone()));
        content.chain(metadata).collect()
    }
}

struct Object {
    key: String,
    size: u64,
    updated: DateTime<Utc>,
    pin: Option<Pin>,
    version: Version,
}

/// Where a resumable upload stands.
enum Upload {
    Complete,
    /// This many bytes are stored.
    Stored(u64),
}

fn is_transient(status: StatusCode) -> bool {
    status.is_server_error() || matches!(status, StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT)
}

impl GcsBlobStore {
    /// `http` must be a [`HttpClient::trusted`] one without an overall timeout.
    pub fn new(http: HttpClient, tokens: Arc<dyn AccessTokens>, config: GcsConfig) -> Result<Self> {
        if config.bucket.is_empty() {
            return Err(Error::Invalid("Google Cloud Storage needs a bucket name (STREAM_GCS_BUCKET)".into()));
        }
        if !config.prefix.is_empty() {
            check_key(&config.prefix)?;
        }
        let backoff = Duration::from_millis(500);
        Ok(Self { http, tokens, config, part_bytes: PART_BYTES, backoff, urls: None, open_pins: None })
    }

    /// Offer signed URLs; without a signer there are none.
    pub fn with_url_signer(self, signer: GcsUrlSigner) -> Self {
        Self { urls: Some(signer), ..self }
    }

    /// How long after its last change an object is kept that another carrier
    /// version pinned, which records no end (`DATA_ARTIFACT_TTL_SECONDS`). For
    /// ever by default.
    pub fn with_open_pins_kept_for(self, window: Duration) -> Self {
        Self { open_pins: Some(window), ..self }
    }

    /// List one object: proves credentials, network and bucket at startup
    /// without the `buckets.get` permission, which object roles do not include.
    pub async fn check_ready(&self) -> Result<()> {
        let checked = self.page("", None, 1).await;
        checked.map(drop).map_err(|e| {
            Error::Unavailable(format!(
                "cannot reach the bucket '{}': {e}. Check that carrier's service account holds \
                 roles/storage.objectAdmin on it.",
                self.config.bucket
            ))
        })
    }

    fn name(&self, key: &str) -> String {
        match self.config.prefix.as_str() {
            "" => key.to_owned(),
            prefix => format!("{prefix}/{key}"),
        }
    }

    fn objects_url(&self) -> String {
        format!("{}/storage/v1/b/{}/o", self.config.endpoint, self.config.bucket)
    }

    fn object_url(&self, key: &str) -> String {
        format!("{}/{}", self.objects_url(), utf8_percent_encode(&self.name(key), NON_ALPHANUMERIC))
    }

    fn upload_url(&self) -> String {
        format!("{}/upload/storage/v1/b/{}/o", self.config.endpoint, self.config.bucket)
    }

    async fn pause(&self, attempt: u32) {
        tokio::time::sleep(self.backoff * 2_u32.saturating_pow(attempt)).await;
    }

    async fn attempt(&self, request: RequestBuilder) -> Result<Response> {
        let token = self.tokens.token(&[SCOPE]).await?;
        self.http.send(request.bearer_auth(token)).await
    }

    /// Send, repeating while Google is unreachable or overloaded. `request`
    /// must be safe to repeat.
    async fn send(&self, what: &str, request: impl Fn() -> RequestBuilder + Send + Sync) -> Result<Response> {
        let mut attempt = 0;
        loop {
            let result = match self.attempt(request()).await {
                Ok(response) if response.status().is_success() => return Ok(response),
                Ok(response) => Err(self.refusal(what, response).await),
                Err(error) => Err(error),
            };
            attempt += 1;
            match result {
                Err(error) if error.is_transient() && attempt < MAX_ATTEMPTS => self.pause(attempt - 1).await,
                result => return result,
            }
        }
    }

    async fn refusal(&self, what: &str, response: Response) -> Error {
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        let reason = body["error"]["message"].as_str().unwrap_or("no details");
        let reason: String = reason.chars().take(300).collect();
        let message = format!("cannot {what} in bucket '{}': HTTP {}: {reason}", self.config.bucket, status.as_u16());
        match status {
            StatusCode::NOT_FOUND => Error::NotFound(message),
            StatusCode::PRECONDITION_FAILED => Error::Conflict(message),
            status if is_transient(status) => Error::Unavailable(message),
            _ => Error::Upstream(message),
        }
    }

    async fn page(&self, prefix: &str, token: Option<&str>, limit: u32) -> Result<Page> {
        let mut query = vec![
            ("prefix", self.name(prefix)),
            ("maxResults", limit.to_string()),
            ("fields", "items(name,size,updated,metadata,generation,metageneration),nextPageToken".to_owned()),
        ];
        query.extend(token.map(|token| ("pageToken", token.to_owned())));
        let what = format!("list '{prefix}'");
        let response = self.send(&what, || self.http.request(Method::GET, &self.objects_url()).query(&query)).await?;
        response.json().await.map_err(|e| Error::Upstream(format!("cannot {what}: {}", e.without_url())))
    }

    async fn objects(&self, prefix: &str) -> Result<Vec<Object>> {
        check_prefix(prefix)?;
        let own = self.name("");
        let mut objects = Vec::new();
        let mut token = None;
        loop {
            let page = self.page(prefix, token.as_deref(), 1000).await?;
            objects.extend(page.items.into_iter().filter_map(|item| {
                let key = item.name.strip_prefix(&own)?.to_owned();
                let pin = item.metadata.get(PIN).filter(|mark| !mark.is_empty()).map(|mark| Pin::parse(mark));
                Some(Object { key, size: item.size.parse().ok()?, updated: item.updated, pin, version: item.version })
            }));
            token = page.next;
            if token.is_none() {
                return Ok(objects);
            }
        }
    }

    /// Delete the objects that still are in the state given, or in any with the
    /// default one; how many were deleted.
    async fn delete_all(&self, objects: Vec<(String, Version)>) -> Result<u64> {
        let deletions = stream::iter(objects).map(|(key, version)| async move {
            let url = self.object_url(&key);
            let condition = version.condition();
            let request = || self.http.request(Method::DELETE, &url).query(&condition);
            match self.send(&format!("delete '{key}'"), request).await {
                Ok(_) => Ok(1),
                // Gone, or not what it was when listed: written again or pinned.
                Err(Error::NotFound(_) | Error::Conflict(_)) => Ok(0),
                Err(e) => Err(e),
            }
        });
        deletions.buffer_unordered(PARALLEL_DELETES).try_fold(0, |sum, n| async move { Ok(sum + n) }).await
    }

    async fn sign(
        &self,
        key: &str,
        method: SignedMethod,
        ttl: Duration,
        content_type: Option<&str>,
        filename: Option<&str>,
    ) -> Result<Option<String>> {
        check_key(key)?;
        let Some(urls) = &self.urls else { return Ok(None) };
        let (bucket, object) = (self.config.bucket.as_str(), self.name(key));
        urls.sign(&SignRequest { bucket, object: &object, method, ttl, content_type, filename }).await.map(Some)
    }

    async fn upload_whole(&self, key: &str, content: Vec<u8>) -> Result<()> {
        let query = [("uploadType", "media"), ("name", &self.name(key))];
        let request = || {
            let request = self.http.request(Method::POST, &self.upload_url()).query(&query);
            // An empty body gets no length by itself, which Google refuses with 411.
            let request = request.header(CONTENT_LENGTH, content.len());
            request.header(CONTENT_TYPE, "application/octet-stream").body(content.clone())
        };
        self.send(&format!("write '{key}'"), request).await.map(drop)
    }

    /// Begin a resumable upload; the URL of its session.
    async fn begin(&self, key: &str) -> Result<String> {
        let query = [("uploadType", "resumable"), ("name", &self.name(key))];
        let request = || {
            let request = self.http.request(Method::POST, &self.upload_url()).query(&query);
            request.header(CONTENT_LENGTH, 0)
        };
        let response = self.send(&format!("write '{key}'"), request).await?;
        let session = response.headers().get(LOCATION).and_then(|v| v.to_str().ok()).map(str::to_owned);
        session.ok_or_else(|| Error::Upstream(format!("cannot write '{key}': no upload session was returned")))
    }

    async fn put(&self, key: &str, session: &str, range: String, body: Vec<u8>) -> Result<Upload> {
        let request = self.http.request(Method::PUT, session);
        let response = self.attempt(request.header(CONTENT_RANGE, range).body(body)).await?;
        match response.status() {
            StatusCode::PERMANENT_REDIRECT => {
                // "bytes=0-41": 42 bytes are stored. No header: none.
                let last =
                    response.headers().get(RANGE).and_then(|v| v.to_str().ok()?.rsplit('-').next()?.parse().ok());
                Ok(Upload::Stored(last.map_or(0, |last: u64| last + 1)))
            }
            status if status.is_success() => Ok(Upload::Complete),
            _ => Err(self.refusal(&format!("write '{key}'"), response).await),
        }
    }

    /// Upload `part`, which starts at `offset`; `total` is known with the last
    /// one. Continues from what Google stored after an interruption.
    async fn upload_part(&self, key: &str, session: &str, offset: u64, part: &[u8], total: Option<u64>) -> Result<()> {
        let end = offset + part.len() as u64;
        let size = total.map_or_else(|| "*".to_owned(), |total| total.to_string());
        let mut stored = offset;
        let mut failures = 0;
        while stored < end {
            let rest = part.get((stored - offset) as usize..).unwrap_or_default().to_vec();
            let mut result = self.put(key, session, format!("bytes {stored}-{}/{size}", end - 1), rest).await;
            if matches!(&result, Err(e) if e.is_transient()) {
                self.pause(failures).await;
                let asked = self.put(key, session, format!("bytes */{size}"), Vec::new()).await;
                if !matches!(&asked, Err(e) if e.is_transient()) {
                    result = asked;
                }
            }
            match result {
                Ok(Upload::Complete) => return Ok(()),
                Ok(Upload::Stored(now)) if now > stored && now <= end => {
                    stored = now;
                    failures = 0;
                    continue;
                }
                Ok(Upload::Stored(now)) if now == stored => {}
                Ok(Upload::Stored(now)) => {
                    return Err(Error::Upstream(format!("cannot write '{key}': {now} bytes stored, sent up to {end}")));
                }
                Err(error) if error.is_transient() => {}
                Err(error) => return Err(error),
            }
            failures += 1;
            if failures >= MAX_ATTEMPTS {
                return Err(Error::Unavailable(format!("cannot write '{key}': the upload makes no progress")));
            }
        }
        match total {
            None => Ok(()),
            Some(_) => Err(Error::Upstream(format!("cannot write '{key}': the upload was not completed"))),
        }
    }
}

#[async_trait]
impl BlobStore for GcsBlobStore {
    /// The object appears once it is complete.
    async fn write(&self, key: &str, mut content: ByteStream) -> Result<(String, u64)> {
        check_key(key)?;
        let mut session = None;
        let mut offset = 0;
        let mut pending = Vec::new();
        while let Some(chunk) = content.next().await {
            pending.extend(chunk?);
            // Strictly more than a part, so that the last one is never empty.
            while pending.len() > self.part_bytes {
                let rest = pending.split_off(self.part_bytes);
                let part = std::mem::replace(&mut pending, rest);
                let url = match &session {
                    Some(url) => url,
                    None => session.insert(self.begin(key).await?),
                };
                self.upload_part(key, url, offset, &part, None).await?;
                offset += part.len() as u64;
            }
        }
        let size = offset + pending.len() as u64;
        match session {
            Some(url) => self.upload_part(key, &url, offset, &pending, Some(size)).await?,
            None => self.upload_whole(key, pending).await?,
        }
        Ok((format!("gs://{}/{}", self.config.bucket, self.name(key)), size))
    }

    async fn read(&self, key: &str) -> Result<ByteStream> {
        check_key(key)?;
        let url = self.object_url(key);
        let request = || self.http.request(Method::GET, &url).query(&[("alt", "media")]);
        let response = self.send(&format!("read '{key}'"), request).await.map_err(|e| match e {
            Error::NotFound(_) => gone(key),
            e => e,
        })?;
        let key = key.to_owned();
        let interrupted = move |e: reqwest::Error| {
            Error::Unavailable(format!("reading stored object '{key}' was interrupted: {}", e.without_url()))
        };
        Ok(response.bytes_stream().map(move |chunk| chunk.map(|b| b.to_vec()).map_err(&interrupted)).boxed())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        Ok(self.objects(prefix).await?.into_iter().map(|object| (object.key, object.size)).collect())
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        check_delete_prefix(prefix)?;
        let objects = self.objects(prefix).await?;
        self.delete_all(objects.into_iter().map(|object| (object.key, Version::default())).collect()).await.map(drop)
    }

    async fn delete_older(&self, prefix: &str, before: DateTime<Utc>) -> Result<u64> {
        let objects = self.objects(prefix).await?;
        let old = objects.into_iter().filter(|o| o.updated < before && !pin::holds(o.pin, o.updated, self.open_pins));
        self.delete_all(old.map(|object| (object.key, object.version)).collect()).await
    }

    async fn pin(&self, key: &str, until: DateTime<Utc>) -> Result<()> {
        check_key(key)?;
        let url = self.object_url(key);
        // Null removes the entry; other metadata stays.
        let body = json!({"metadata": {PIN: Pin::mark(until)}});
        let request = || self.http.request(Method::PATCH, &url).query(&[("fields", "name")]).json(&body);
        self.send(&format!("pin '{key}'"), request).await.map(drop).map_err(|e| match e {
            Error::NotFound(_) => gone(key),
            e => e,
        })
    }

    async fn signed_url(
        &self,
        key: &str,
        method: SignedMethod,
        ttl: Duration,
        content_type: Option<&str>,
    ) -> Result<Option<String>> {
        self.sign(key, method, ttl, content_type, None).await
    }

    async fn signed_download_url(
        &self,
        key: &str,
        filename: &str,
        content_type: &str,
        ttl: Duration,
    ) -> Result<Option<String>> {
        self.sign(key, SignedMethod::Get, ttl, Some(content_type), Some(filename)).await
    }
}

#[cfg(test)]
mod tests;
