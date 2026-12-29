use std::time::Duration;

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

/// How a caller that does not hold a task looks after a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodingPace {
    /// Between two calls of [`CodingService::look`].
    pub poll: Duration,
    /// A conversation that takes longer is given up.
    pub limit: Duration,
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
    /// The result of [`Self::wait`] if the conversation has ended. By default
    /// this waits for it.
    async fn look(&self, conversation_id: &str, task: &CodingTask) -> Result<Option<Value>> {
        self.wait(conversation_id, task).await.map(Some)
    }
    fn pace(&self) -> CodingPace {
        CodingPace { poll: Duration::from_secs(10), limit: Duration::from_secs(3600) }
    }
    /// Stop the conversation and remove it. Idempotent.
    async fn close(&self, conversation_id: &str) -> Result<()>;
}
