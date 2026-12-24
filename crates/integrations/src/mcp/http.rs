//! The streamable-HTTP transport, client side.

use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{Error, Value};
use carrier_net::HttpClient;
use futures::StreamExt;
use reqwest::{Method, RequestBuilder, Response};
use tokio::time::Instant;

use super::protocol::{answer, initialize_params, notification, request, Rpc, VERSION};
use crate::shared::http::{context, ApiError, ApiResult};
use crate::shared::json::cut;
use crate::shared::sse::EventStream;

const SESSION: &str = "mcp-session-id";
const MAX_MESSAGE: usize = 32 << 20;
/// Ending a session is a courtesy; nobody waits for it long.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// One initialized session. Nothing of it survives between uses, so the
/// credential in `headers` is always a fresh one.
pub struct HttpSession {
    http: HttpClient,
    url: String,
    headers: Vec<(&'static str, String)>,
    deadline: Instant,
    session: Option<String>,
    version: String,
    next_id: u64,
}

impl HttpSession {
    /// Connect to `url` and shake hands. `timeout` is for everything done in
    /// the session.
    pub async fn open(
        http: HttpClient,
        url: &str,
        headers: Vec<(&'static str, String)>,
        timeout: Duration,
    ) -> ApiResult<Self> {
        let deadline = Instant::now() + timeout;
        let mut session =
            Self { http, url: url.to_owned(), headers, deadline, session: None, version: VERSION.into(), next_id: 1 };
        let hello = session.request("initialize", initialize_params()).await?;
        if let Some(version) = hello["protocolVersion"].as_str() {
            version.clone_into(&mut session.version);
        }
        session.send(&notification("notifications/initialized")).await?;
        Ok(session)
    }

    fn prepare(&self, method: Method) -> RequestBuilder {
        let mut request = self
            .http
            .request(method, &self.url)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", &self.version)
            .timeout(self.deadline.saturating_duration_since(Instant::now()));
        for (name, value) in &self.headers {
            request = request.header(*name, value);
        }
        if let Some(session) = &self.session {
            request = request.header(SESSION, session);
        }
        request
    }

    async fn send(&mut self, message: &Value) -> ApiResult<Response> {
        let response = self.http.send(self.prepare(Method::POST).json(message)).await;
        let response = response.map_err(|e| context("MCP server", e))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let body = carrier_net::mask::mask_text(&cut(&body, 300));
            let message = format!("MCP server answered {}: {body}", status.as_u16());
            return Err(ApiError::refused(status.as_u16(), message.trim_end_matches([':', ' ']).to_owned()));
        }
        if let Some(session) = response.headers().get(SESSION).and_then(|v| v.to_str().ok()) {
            self.session = Some(session.to_owned());
        }
        Ok(response)
    }

    /// Tell the server that the session is over.
    pub async fn close(self) {
        if self.session.is_some() {
            let request = self.prepare(Method::DELETE).timeout(CLOSE_TIMEOUT);
            if let Err(error) = self.http.send(request).await {
                tracing::debug!(%error, "ending an MCP session failed");
            }
        }
    }
}

#[async_trait]
impl Rpc for HttpSession {
    async fn request(&mut self, method: &str, params: Value) -> ApiResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let response = self.send(&request(id, method, &params)).await?;
        let kind = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let events = kind.starts_with("text/event-stream");
        let mut chunks = response.bytes_stream();
        let mut buffer = Vec::new();
        let mut stream = EventStream::default();
        while let Some(chunk) = chunks.next().await {
            let lost = |_| Error::Unavailable(format!("the MCP connection was lost during {method}"));
            let chunk = chunk.map_err(lost)?;
            if !events {
                buffer.extend_from_slice(&chunk);
            } else {
                for data in stream.feed(&chunk) {
                    // The server may keep the stream open after the answer.
                    let message = serde_json::from_str(&data).unwrap_or_default();
                    if let Some(result) = answer(&message, id) {
                        return Ok(result?);
                    }
                }
            }
            if buffer.len().max(stream.pending()) > MAX_MESSAGE {
                return Err(Error::Upstream(format!("the MCP answer to {method} is too large")).into());
            }
        }
        let message = serde_json::from_slice(&buffer).unwrap_or_default();
        let missing = || Err(Error::Upstream(format!("the MCP server gave no answer to {method}")));
        Ok(answer(&message, id).unwrap_or_else(missing)?)
    }
}
