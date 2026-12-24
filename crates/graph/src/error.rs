use serde::{Deserialize, Serialize};

use crate::checkpoint::StoreError;

/// Why a step failed, as stored in the checkpoint and shown to users.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepFailure {
    pub node: String,
    pub error: String,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("run '{0}' has no checkpoint")]
    UnknownRun(String),
    #[error("run '{0}' already has a checkpoint")]
    AlreadyStarted(String),
    #[error("run '{run_id}' is not waiting at '{node}'")]
    NotWaiting { run_id: String, node: String },
    #[error("observer failed: {0}")]
    Observer(String),
}
