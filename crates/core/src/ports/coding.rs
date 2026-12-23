use async_trait::async_trait;

use crate::{Result, Value};

/// Work for a remote coding service.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodingTask {
    /// Repository, or several separated by commas.
    pub repo: String,
    pub branch: Option<String>,
    pub instructions: String,
    /// Continue this conversation; the service starts a new one if it is gone.
    pub conversation_id: Option<String>,
}

/// A service that does coding tasks in conversations (OpenHands). Starting and
/// waiting are separate so the caller can save the conversation id in between.
#[async_trait]
pub trait CodingService: Send + Sync {
    /// Send the task; the id of the conversation working on it.
    async fn start(&self, task: &CodingTask) -> Result<String>;
    /// Wait until the conversation ends. The result
    /// (`conversation_id`, `execution_status`, `conversation_url`, …) is what
    /// the step stores.
    async fn wait(&self, conversation_id: &str, task: &CodingTask) -> Result<Value>;
    /// Stop the conversation and remove it. Idempotent.
    async fn close(&self, conversation_id: &str) -> Result<()>;
}
