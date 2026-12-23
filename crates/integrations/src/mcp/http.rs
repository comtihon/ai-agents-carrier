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
            if buffer.len().max(stream.pending.len()) > MAX_MESSAGE {
                return Err(Error::Upstream(format!("the MCP answer to {method} is too large")).into());
            }
        }
        let message = serde_json::from_slice(&buffer).unwrap_or_default();
        let missing = || Err(Error::Upstream(format!("the MCP server gave no answer to {method}")));
        Ok(answer(&message, id).unwrap_or_else(missing)?)
    }
}

/// Splits server-sent events into the data of each.
#[derive(Default)]
struct EventStream {
    pending: Vec<u8>,
    data: Vec<String>,
}

impl EventStream {
    fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let searched = self.pending.len();
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        let mut from = searched;
        while let Some(end) = self.pending[from..].iter().position(|b| *b == b'\n').map(|i| from + i) {
            let line = String::from_utf8_lossy(&self.pending[start..end]);
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
            start = end + 1;
            from = start;
        }
        self.pending.drain(..start);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_arrive_in_any_pieces() {
        let text = b": hi\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\nid: 3\ndata:x\n\n\n\ndata: unfinished";
        for size in [1, 2, 7, text.len()] {
            let mut stream = EventStream::default();
            let events: Vec<_> = text.chunks(size).flat_map(|chunk| stream.feed(chunk)).collect();
            assert_eq!(events, ["{\"a\":\n1}", "x"], "{size}");
        }
    }
}
