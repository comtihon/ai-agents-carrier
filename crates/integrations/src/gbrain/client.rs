//! Calls to gbrain, which is an MCP server.

use std::sync::Arc;
use std::time::Duration;

use carrier_core::{Error, Object, Result, Value};
use carrier_net::{HttpClient, TokenCache};
use reqwest::Method;
use tokio::time::Instant;

use super::settings::{BrainAuth, OAuthClient, TokenAuthMethod};
use crate::mcp::{call_tool, list_tools, HttpSession, Rpc};
use crate::shared::http::{context, exchange, ApiError, ApiResult, Status};
use crate::shared::json::{cut, items};

const RUN_ID: &str = "x-carrier-run-id";
const CONNECT_RETRY: Duration = Duration::from_secs(1);
const DEFAULT_LIFETIME: f64 = 300.0;

/// Tokens of all OAuth clients in use.
pub(super) type Tokens = Arc<TokenCache<OAuthClient>>;

/// One call.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrainCall<'a> {
    /// The carrier run it is made for; gbrain's audit log names it.
    pub run_id: Option<&'a str>,
    /// Instead of the brain's own time limit.
    pub timeout: Option<Duration>,
}

/// Why a call failed. The text is safe to show to an agent.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{error}")]
pub struct BrainError {
    /// What went wrong.
    pub error: Error,
    /// gbrain's error code, if it gave one: `maintenance_busy`, …
    pub code: Option<String>,
    /// The error object the code came in, e.g. with `retry_after_ms`.
    pub data: Box<Object>,
}

impl From<Error> for BrainError {
    fn from(error: Error) -> Self {
        Self { error, code: None, data: Box::default() }
    }
}

impl From<BrainError> for Error {
    fn from(error: BrainError) -> Self {
        error.error
    }
}

/// A connection to one brain with carrier's own credential.
#[derive(Clone)]
pub struct BrainClient {
    pub(super) http: HttpClient,
    pub(super) url: String,
    pub(super) auth: BrainAuth,
    pub(super) tokens: Tokens,
    pub(super) tool_prefix: String,
    pub(super) timeout: Duration,
}

enum Ask<'a> {
    Tools,
    Call(&'a str, &'a Object),
}

/// What a tool returned: its text as JSON if it is JSON.
fn content(result: &Value) -> Value {
    let texts = items(&result["content"]).iter().filter(|item| item["type"] == "text");
    let texts: Vec<_> = texts.filter_map(|item| item["text"].as_str()).filter(|t| !t.is_empty()).collect();
    if texts.is_empty() {
        return match &result["structuredContent"] {
            Value::Null => Value::String(String::new()),
            structured => structured.clone(),
        };
    }
    let text = texts.join("\n");
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

/// The object with gbrain's error code: the answer itself or its `error`.
fn coded(answer: &Value) -> Option<(String, Object)> {
    [answer, &answer["error"]].into_iter().find_map(|object| {
        let code = object["code"].as_str()?;
        Some((code.to_owned(), object.as_object()?.clone()))
    })
}

impl BrainClient {
    /// Call `tool` (without prefix) and return its parsed content. Null
    /// arguments are left out.
    pub async fn call(&self, tool: &str, arguments: &Object, options: BrainCall<'_>) -> Result<Value, BrainError> {
        let given = arguments.iter().filter(|(_, value)| !value.is_null());
        let arguments: Object = given.map(|(name, value)| (name.clone(), value.clone())).collect();
        let name = format!("{}{tool}", self.tool_prefix);
        let result = self.ask(&Ask::Call(&name, &arguments), options).await?;
        let answer = content(&result);
        if result["isError"] != true {
            return Ok(answer);
        }
        let detail = answer.as_str().map_or_else(|| answer.to_string(), str::to_owned);
        let detail = if detail.is_empty() { "no detail".to_owned() } else { cut(&detail, 2000) };
        let (code, data) = coded(&answer).map_or((None, Object::new()), |(code, data)| (Some(code), data));
        Err(BrainError {
            error: Error::Upstream(format!("gbrain tool '{tool}' failed: {detail}")),
            code,
            data: Box::new(data),
        })
    }

    /// Whether gbrain answers.
    pub async fn status(&self) -> Status {
        if self.call("get_brain_health", &Object::new(), BrainCall::default()).await.is_ok() {
            return Status::ok(None);
        }
        // The tool may be missing or not granted to this key.
        match self.ask(&Ask::Tools, BrainCall::default()).await {
            Ok(_) => Status::ok(Some("get_brain_health unavailable; tool listing succeeded".into())),
            Err(error) => Status::unavailable(error),
        }
    }

    async fn ask(&self, ask: &Ask<'_>, options: BrainCall<'_>) -> Result<Value> {
        let deadline = Instant::now() + options.timeout.unwrap_or(self.timeout);
        let (mut reconnected, mut renewed) = (false, false);
        loop {
            let failed = match self.open(options.run_id, deadline).await? {
                Ok(mut session) => {
                    let answer = match ask {
                        Ask::Tools => list_tools(&mut session as &mut dyn Rpc).await.map(Value::Array),
                        Ask::Call(name, arguments) => call_tool(&mut session, name, arguments).await,
                    };
                    session.close().await;
                    match answer {
                        Ok(answer) => return Ok(answer),
                        Err(error) => error,
                    }
                }
                // Nothing was asked yet, so this cannot do anything twice.
                Err(error) if error.status.is_none() && error.error.is_transient() && !reconnected => {
                    if Instant::now() + CONNECT_RETRY >= deadline {
                        return Err(context("gbrain", error.error));
                    }
                    reconnected = true;
                    tokio::time::sleep(CONNECT_RETRY).await;
                    continue;
                }
                Err(error) => error,
            };
            match &self.auth {
                BrainAuth::ClientCredentials(client) if failed.is(401) && !renewed => {
                    renewed = true;
                    self.tokens.invalidate(client);
                }
                _ if failed.is(401) => {
                    return Err(Error::Upstream("gbrain refused the credential (HTTP 401)".into()));
                }
                _ => return Err(context("gbrain", failed.error)),
            }
        }
    }

    async fn open(&self, run_id: Option<&str>, deadline: Instant) -> Result<ApiResult<HttpSession>> {
        let bearer = match &self.auth {
            BrainAuth::ApiKey(key) => key.clone(),
            BrainAuth::ClientCredentials(client) => self.tokens.get(client.clone(), || self.mint(client)).await?,
        };
        let mut headers = Vec::new();
        if !bearer.is_empty() {
            headers.push(("authorization", format!("Bearer {bearer}")));
        }
        if let Some(run_id) = run_id.filter(|id| !id.is_empty()) {
            headers.push((RUN_ID, run_id.to_owned()));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Err(ApiError::from(Error::Unavailable("it did not answer in time".into()))));
        }
        Ok(HttpSession::open(self.http.clone(), &self.url, headers, left).await)
    }

    async fn mint(&self, client: &OAuthClient) -> Result<(String, Duration)> {
        const WHAT: &str = "gbrain token endpoint";
        let mut form = vec![("grant_type", "client_credentials")];
        if !client.scope.is_empty() {
            form.push(("scope", &client.scope));
        }
        let mut request = self.http.request(Method::POST, &client.token_url).header("accept", "application/json");
        match client.method {
            TokenAuthMethod::ClientSecretBasic => {
                request = request.basic_auth(&client.client_id, Some(&client.client_secret));
            }
            TokenAuthMethod::ClientSecretPost => {
                form.push(("client_id", &client.client_id));
                form.push(("client_secret", &client.client_secret));
            }
        }
        let reply = exchange(&self.http, request.form(&form), self.timeout).await.map_err(|e| context(WHAT, e))?;
        if reply.status != 200 {
            // Its text may repeat what was sent.
            return Err(ApiError::refused(reply.status, format!("{WHAT} answered HTTP {}", reply.status)).into());
        }
        let body = reply.json();
        let token = body["access_token"].as_str().filter(|t| !t.is_empty());
        let token = token.ok_or_else(|| Error::Upstream(format!("{WHAT} answered without an access_token")))?;
        let lifetime = crate::shared::json::text(&body["expires_in"]).parse().unwrap_or(DEFAULT_LIFETIME);
        Ok((token.to_owned(), Duration::try_from_secs_f64(lifetime).unwrap_or_default()))
    }
}
