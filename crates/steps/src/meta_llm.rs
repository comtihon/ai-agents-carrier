use std::sync::Arc;

use carrier_core::ports::{ChatMessage, ChatRequest, ChatRole, LlmProvider};
use carrier_core::Result;

/// The small model carrier itself asks: advice on approvals, shortened
/// messages.
#[derive(Clone)]
pub struct MetaLlm {
    llms: Arc<dyn LlmProvider>,
    provider: Option<String>,
    model: Option<String>,
}

impl MetaLlm {
    /// `provider` and `model`: `META_LLM_PROVIDER` / `META_LLM_MODEL`, `None`
    /// for the deployment's defaults.
    pub fn new(llms: Arc<dyn LlmProvider>, provider: Option<String>, model: Option<String>) -> Self {
        Self { llms, provider, model }
    }

    /// The model's name for people.
    pub fn name(&self) -> &str {
        self.model.as_deref().or(self.provider.as_deref()).unwrap_or_default()
    }

    pub async fn ask(&self, prompt: String, max_tokens: u32) -> Result<String> {
        let request = ChatRequest {
            model: self.model.clone(),
            messages: vec![ChatMessage::new(ChatRole::User, prompt)],
            max_tokens: Some(max_tokens),
            ..ChatRequest::default()
        };
        Ok(self.llms.get(self.provider.as_deref())?.chat(request).await?.message.content)
    }
}
