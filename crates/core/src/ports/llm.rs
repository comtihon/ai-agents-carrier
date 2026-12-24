use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::{Result, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn new(role: ChatRole, content: impl Into<String>) -> Self {
        Self { role, content: content.into(), tool_calls: Vec::new(), tool_call_id: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    /// `None` = the provider's default.
    pub model: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    /// Constrain the answer to this JSON Schema where the provider can.
    pub response_schema: Option<Value>,
    pub max_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone)]
pub struct ChatResponse {
    pub message: ChatMessage,
    pub usage: Usage,
    pub model: String,
}

/// A part of an answer that is still being made.
#[derive(Debug, Clone)]
pub enum ChatEvent {
    /// The next piece of the text; never empty.
    Text(String),
    /// The whole answer, tool calls and usage included. Always the last event.
    Done(ChatResponse),
}

/// An answer as it is made. It ends with [`ChatEvent::Done`] or an error; what
/// came before an error is not an answer. Dropping it cancels the request.
pub type ChatStream = BoxStream<'static, Result<ChatEvent>>;

/// One LLM API. [`crate::Error::Exhausted`] when out of quota or credits.
#[async_trait]
pub trait Llm: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse>;

    /// [`Self::chat`] for someone who watches. An API that cannot stream gives
    /// its text in one piece.
    async fn chat_stream(&self, request: ChatRequest) -> Result<ChatStream> {
        let answer = self.chat(request).await?;
        let text = Some(answer.message.content.clone()).filter(|text| !text.is_empty());
        let events = text.map(ChatEvent::Text).into_iter().chain([ChatEvent::Done(answer)]);
        Ok(stream::iter(events.map(Ok).collect::<Vec<_>>()).boxed())
    }
}

/// Finds a configured LLM by provider name (`None` = the default one).
pub trait LlmProvider: Send + Sync {
    fn get(&self, provider: Option<&str>) -> Result<std::sync::Arc<dyn Llm>>;
    fn names(&self) -> Vec<String>;
}
