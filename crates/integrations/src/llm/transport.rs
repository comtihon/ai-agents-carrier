//! What the three wire formats share: sending, retrying and reading errors.

use std::future::Future;
use std::time::Duration;

use carrier_core::ports::{ChatMessage, ChatRequest, ChatResponse, ChatRole, ToolCall, Usage};
use carrier_core::{Error, Result, Value};
use carrier_net::mask::mask_text;
use carrier_net::HttpClient;
use reqwest::{Method, RequestBuilder, Response};

use super::LlmEndpoint;
use crate::shared::http::{exchange, read_reply, Reply};
use crate::shared::json::{cut, first_text, text};

/// Long: a reasoning model may think for minutes before the first byte.
const TIMEOUT: Duration = Duration::from_secs(600);
const ATTEMPTS: u32 = 3;
/// A longer `Retry-After` is not worth holding the step for.
const MAX_WAIT: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const FIRST_WAIT: Duration = Duration::from_millis(1000);
#[cfg(test)]
const FIRST_WAIT: Duration = Duration::from_millis(5);

/// One request to one provider. Owned, because a streamed answer outlives the
/// call that asked for it.
pub(super) struct Call {
    pub http: HttpClient,
    pub endpoint: LlmEndpoint,
    pub credential: String,
    pub model: String,
    pub max_tokens: u32,
    pub request: ChatRequest,
}

/// Where and how a provider wants its request.
pub(super) struct Wire {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Value,
}

/// Why an attempt failed, and how long the provider wants to be left alone.
type Failure = (Error, Option<Duration>);

impl Call {
    /// System messages joined: every API but OpenAI's takes them apart.
    pub fn system(&self) -> String {
        let system = self.request.messages.iter().filter(|m| m.role == ChatRole::System);
        system.map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n")
    }

    /// The other messages.
    pub fn turns(&self) -> impl Iterator<Item = &ChatMessage> {
        self.request.messages.iter().filter(|m| m.role != ChatRole::System)
    }

    pub fn response(&self, content: String, tool_calls: Vec<ToolCall>, usage: Usage, model: &Value) -> ChatResponse {
        let model = model.as_str().unwrap_or(&self.model).to_owned();
        let message = ChatMessage { role: ChatRole::Assistant, content, tool_calls, tool_call_id: None };
        ChatResponse { message, usage, model }
    }

    /// An error with the provider and the model in front.
    pub fn error(&self, kind: fn(String) -> Error, why: &str) -> Error {
        kind(format!("LLM provider '{}' ({}): {}", self.endpoint.name, self.model, mask_text(why)))
    }

    /// The answer was cut at the length limit in the middle of a tool call.
    pub fn cut_tool_call(&self) -> Error {
        self.error(Error::Upstream, "the answer reached max_tokens before its tool call was complete")
    }

    fn build(&self, wire: &Wire) -> RequestBuilder {
        let request = self.http.request(Method::POST, &wire.url).json(&wire.body);
        wire.headers.iter().fold(request, |request, (name, value)| request.header(*name, value))
    }

    fn unreachable(&self, error: &Error) -> Failure {
        (self.error(kind_of(error), &error.to_string()), None)
    }

    /// The whole answer.
    pub async fn post(&self, wire: &Wire) -> Result<Value> {
        self.retried(|| async {
            match exchange(&self.http, self.build(wire), TIMEOUT).await {
                Ok(reply) if reply.is_success() => Ok(reply.json()),
                Ok(reply) => Err((self.refusal(&reply), reply.retry_after)),
                Err(error) => Err(self.unreachable(&error)),
            }
        })
        .await
    }

    /// An answer that has begun. It may take as long as it wants, as long as
    /// it does not fall silent: the client ends a connection that does.
    pub async fn open(&self, wire: &Wire) -> Result<Response> {
        self.retried(|| async {
            let response = self.http.send(self.build(wire)).await.map_err(|error| self.unreachable(&error))?;
            if response.status().is_success() {
                return Ok(response);
            }
            let reply = read_reply(response).await.map_err(|error| self.unreachable(&error))?;
            Err((self.refusal(&reply), reply.retry_after))
        })
        .await
    }

    /// Brief overload and rate limits are waited out.
    async fn retried<T, F>(&self, attempt_once: impl Fn() -> F + Send) -> Result<T>
    where
        F: Future<Output = Result<T, Failure>> + Send,
    {
        let mut wait = FIRST_WAIT;
        let mut attempt = 1;
        loop {
            let (error, pause) = match attempt_once().await {
                Ok(answer) => return Ok(answer),
                Err(failure) => failure,
            };
            let pause = pause.unwrap_or(wait);
            let worth_it = match &error {
                Error::Unavailable(_) => true,
                Error::Exhausted(why) => !out_of_credit(why),
                _ => false,
            };
            if !worth_it || attempt == ATTEMPTS || pause > MAX_WAIT {
                return Err(error);
            }
            tracing::info!(provider = self.endpoint.name, attempt, %error, "LLM request is repeated");
            tokio::time::sleep(pause).await;
            wait *= 2;
            attempt += 1;
        }
    }

    fn refusal(&self, reply: &Reply) -> Error {
        let body = reply.json();
        // Gemini wraps an error in a list on some endpoints.
        let error = if body.is_array() { &body[0]["error"] } else { &body["error"] };
        let code = first_text([&error["type"], &error["status"], &error["code"]]);
        let message = first_text([&error["message"], error, &body["message"]]);
        let message = if message.is_empty() { reply.excerpt(300) } else { cut(&message, 500) };
        let why = format!("HTTP {} {code}: {message}", reply.status);
        self.error(kind_of_status(reply.status, &format!("{} {why}", text(&error["code"]))), &why)
    }

    /// An error the provider reports in the middle of an answer. The status is
    /// gone by then; most say it in other words.
    pub fn broken(&self, error: &Value) -> Error {
        let names = [&error["code"], &error["type"], &error["status"]].map(text);
        let said = names.iter().find_map(|name| match name.to_lowercase().as_str() {
            "rate_limit_error" | "rate_limit_exceeded" | "resource_exhausted" => Some(429),
            "overloaded_error" | "api_error" | "server_error" | "timeout_error" | "unavailable" | "internal"
            | "deadline_exceeded" => Some(503),
            "invalid_request_error" | "invalid_argument" => Some(400),
            number => number.parse().ok().filter(|status| (400..600).contains(status)),
        });
        let message = first_text([&error["message"], error]);
        let name = names.iter().find(|name| !name.is_empty()).map_or("error", String::as_str);
        let why = format!("the answer broke off with {name}: {}", cut(&message, 500));
        self.error(kind_of_status(said.unwrap_or_default(), &why), &why)
    }
}

fn kind_of_status(status: u16, why: &str) -> fn(String) -> Error {
    match status {
        402 | 429 => Error::Exhausted,
        _ if out_of_credit(why) => Error::Exhausted,
        408 | 500..=599 => Error::Unavailable,
        400 | 413 | 422 => Error::Invalid,
        _ => Error::Upstream,
    }
}

fn kind_of(error: &Error) -> fn(String) -> Error {
    match error {
        Error::Unavailable(_) => Error::Unavailable,
        Error::Forbidden(_) => Error::Forbidden,
        _ => Error::Upstream,
    }
}

/// Whether waiting a moment cannot help. Some providers say so with 400 or 403.
fn out_of_credit(why: &str) -> bool {
    let why = why.to_lowercase();
    ["insufficient_quota", "credit balance", "billing_error", "insufficient credits", "exceeded your current quota"]
        .iter()
        .any(|sign| why.contains(sign))
}
