//! LLM APIs for agents: the provider's own protocol, carrier's key.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::glob_match;
use carrier_core::{json, Error, Value};
use carrier_net::HttpClient;
use reqwest::{Method, Response};

use super::{Audit, Gate, Sender};
use crate::llm::{LlmApi, LlmClients, LlmEndpoint};
use crate::shared::json::text;

const FORWARDED: [&str; 6] =
    ["content-type", "accept", "anthropic-version", "anthropic-beta", "openai-beta", "user-agent"];
/// Describe the connection to the provider, not the one to the agent.
const HOP_BY_HOP: [&str; 5] = ["content-length", "transfer-encoding", "connection", "content-encoding", "keep-alive"];
const TIMEOUT: Duration = Duration::from_secs(600);

/// `/llm-proxy/<provider>/<path>` without its HTTP part.
pub struct LlmProxy {
    gate: Gate,
    providers: Arc<Vec<LlmEndpoint>>,
    clients: LlmClients,
}

/// A request of an agent's SDK.
pub struct LlmRequest<'a> {
    /// First part of the path.
    pub provider: &'a str,
    /// The rest of the path.
    pub path: &'a str,
    /// Query string without `?`.
    pub query: &'a str,
    /// Who sends it.
    pub sender: Sender<'a>,
    /// All headers, names in lower case.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

/// The provider's answer: relay status, headers and the body as it arrives.
pub struct Forwarded {
    /// HTTP status.
    pub status: u16,
    /// Headers to relay.
    pub headers: Vec<(String, Vec<u8>)>,
    /// The answer whose body is to be streamed on.
    pub body: Response,
}

/// Why a request was not forwarded, in the shape SDKs understand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmRefusal {
    /// HTTP status.
    pub status: u16,
    /// Error type as Anthropic names them.
    pub kind: &'static str,
    /// For people.
    pub message: String,
}

impl LlmRefusal {
    fn new(status: u16, kind: &'static str, message: impl Into<String>) -> Self {
        Self { status, kind, message: message.into() }
    }

    /// The JSON body.
    pub fn body(&self) -> Value {
        json!({"error": {"type": self.kind, "message": self.message}})
    }
}

/// `path` below `base`; `/v1` is not repeated when both have it.
fn upstream_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let mut path = path.trim_start_matches('/');
    if base.ends_with("/v1") && (path == "v1" || path.starts_with("v1/")) {
        path = path[2..].trim_start_matches('/');
    }
    if path.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{path}")
    }
}

impl LlmProxy {
    /// A proxy to `providers`.
    pub fn new(gate: Gate, providers: Vec<LlmEndpoint>, clients: LlmClients) -> Self {
        Self { gate, providers: Arc::new(providers), clients }
    }

    fn http(&self) -> &HttpClient {
        &self.clients.http
    }

    /// Check a request and send it on with carrier's key.
    pub async fn forward(&self, request: LlmRequest<'_>) -> Result<Forwarded, LlmRefusal> {
        let name = request.provider;
        let provider = self.providers.iter().find(|p| p.name == name);
        let covers = |grant: &carrier_auth::grants::AgentGrant| provider.is_some() && grant.llm.contains_key(name);
        let admitted = self.gate.admit("llm", name, &request.sender, &covers, "provider not granted").await;
        let (sender, provider) = match (admitted, provider) {
            (Ok(sender), Some(provider)) => (sender, provider),
            (Err(Error::Unauthorized(_)), _) => {
                return Err(LlmRefusal::new(401, "authentication_error", "invalid grant"));
            }
            _ => return Err(LlmRefusal::new(403, "permission_error", "provider or sender not authorized")),
        };
        let audit = Audit::new("llm", name);
        let header = |name: &str| request.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());

        let is_json = header("content-type").is_none_or(|kind| kind.contains("json"));
        let body: Value = if is_json { serde_json::from_slice(&request.body).unwrap_or_default() } else { Value::Null };
        let model = text(&body["model"]);
        let item = if model.is_empty() { "-" } else { &model };
        let refuse = |outcome: &str, refusal: LlmRefusal| {
            audit.log(Some(&sender), item, outcome, None);
            Err(refusal)
        };
        if request
            .path
            .split(['/', '\\'])
            .any(|part| matches!(part.to_lowercase().as_str(), ".." | "%2e%2e" | ".%2e" | "%2e."))
        {
            return refuse("invalid path", LlmRefusal::new(400, "invalid_request_error", "invalid path"));
        }
        if !model.is_empty() {
            let ceiling = &provider.allowed_models;
            let offered = ceiling.is_empty() || ceiling.iter().any(|glob| glob_match(glob, &model));
            if !offered || !sender.grant.model_allowed(name, &model) {
                let refusal = LlmRefusal::new(403, "permission_error", format!("model '{model}' not granted"));
                return refuse("model denied", refusal);
            }
        } else if request.sender.method.eq_ignore_ascii_case("POST") {
            let refusal = LlmRefusal::new(400, "invalid_request_error", "request names no model");
            return refuse("no model", refusal);
        }

        let url = upstream_url(&provider.base_url, request.path);
        let key = match self.clients.credential(&provider.credential, name, &url).await {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!(provider = name, %error, "no key for an agent's LLM request");
                return refuse("no upstream key", LlmRefusal::new(503, "api_error", "provider not configured"));
            }
        };
        let url = if request.query.is_empty() { url } else { format!("{url}?{}", request.query) };
        let method = Method::from_bytes(request.sender.method.as_bytes()).unwrap_or(Method::POST);
        let mut upstream = self.http().request(method, &url).timeout(TIMEOUT);
        for (name, value) in request.headers.iter().filter(|(n, _)| FORWARDED.contains(&n.as_str())) {
            upstream = upstream.header(name, value);
        }
        upstream = match provider.api {
            LlmApi::Anthropic => upstream.header("x-api-key", &key),
            LlmApi::OpenAi | LlmApi::Gemini => upstream.bearer_auth(&key),
        };
        if !request.body.is_empty() {
            upstream = upstream.body(request.body.clone());
        }
        let response = match self.http().send(upstream).await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(provider = name, %error, "an agent's LLM request failed");
                return refuse("upstream unreachable", LlmRefusal::new(502, "api_error", "upstream unreachable"));
            }
        };
        let status = response.status().as_u16();
        audit.log(Some(&sender), item, if status < 400 { "ok" } else { "error" }, Some(status));
        let relayed = response.headers().iter().filter(|(name, _)| !HOP_BY_HOP.contains(&name.as_str()));
        let headers = relayed.map(|(name, value)| (name.to_string(), value.as_bytes().to_vec())).collect();
        Ok(Forwarded { status, headers, body: response })
    }
}

#[cfg(test)]
mod tests {
    use super::upstream_url;

    #[test]
    fn versions_are_not_repeated() {
        for (base, path, expected) in [
            ("https://api.anthropic.com", "v1/messages", "https://api.anthropic.com/v1/messages"),
            ("https://openrouter.ai/api/v1", "v1/chat/completions", "https://openrouter.ai/api/v1/chat/completions"),
            ("https://openrouter.ai/api/v1/", "/chat/completions", "https://openrouter.ai/api/v1/chat/completions"),
            ("https://x/v1", "v1", "https://x/v1"),
            ("https://x/v1", "v12/a", "https://x/v1/v12/a"),
        ] {
            assert_eq!(upstream_url(base, path), expected);
        }
    }
}
