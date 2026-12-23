//! What the three wire formats share: sending, retrying and reading errors.

use std::time::Duration;

use carrier_core::ports::{ChatMessage, ChatRequest, ChatResponse, ChatRole, ToolCall, Usage};
use carrier_core::{Error, Result, Value};
use carrier_net::mask::mask_text;
use carrier_net::HttpClient;
use reqwest::{Method, RequestBuilder};

use super::LlmEndpoint;
use crate::shared::http::{exchange, Reply};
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

/// One request to one provider.
pub(super) struct Call<'a> {
    pub http: &'a HttpClient,
    pub endpoint: &'a LlmEndpoint,
    pub credential: &'a str,
    pub model: &'a str,
    pub max_tokens: u32,
    pub request: &'a ChatRequest,
}

impl Call<'_> {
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
        let model = model.as_str().unwrap_or(self.model).to_owned();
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

    /// POST `body`; brief overload and rate limits are waited out.
    pub async fn post(
        &self,
        url: &str,
        body: &Value,
        authorize: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Value> {
        let mut wait = FIRST_WAIT;
        let mut attempt = 1;
        loop {
            let request = authorize(self.http.request(Method::POST, url)).json(body);
            let (error, pause) = match exchange(self.http, request, TIMEOUT).await {
                Ok(reply) if reply.is_success() => return Ok(reply.json()),
                Ok(reply) => (self.refusal(&reply), reply.retry_after),
                Err(error) => (self.error(kind_of(&error), &error.to_string()), None),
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
        let kind = match reply.status {
            402 | 429 => Error::Exhausted,
            _ if out_of_credit(&format!("{} {why}", text(&error["code"]))) => Error::Exhausted,
            408 | 500..=599 => Error::Unavailable,
            400 | 413 | 422 => Error::Invalid,
            _ => Error::Upstream,
        };
        self.error(kind, &why)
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
