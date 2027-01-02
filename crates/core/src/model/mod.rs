//! Stored and transmitted data. One file per aggregate.

mod access;
mod agent;
mod agent_model;
mod builtin_agent;
mod data_ref;
mod owned;
mod run;
mod workflow;

pub use access::{
    ApprovalLevel, Caller, Grant, GrantAccess, GranteeType, Ownership, Permission, Subject, TeamRole, Visibility,
};
pub use agent::{AgentAddon, AgentDefinition, AgentProtocol, Capabilities, GitAccess, RuntimeKind, ServerSetting};
pub use agent_model::is_claude_code;
pub use builtin_agent::{ADDITIONAL_INSTRUCTIONS, BUILTIN_AGENT_IDS, GIT_ORIGIN};
pub use data_ref::{DataRef, DataShape};
pub use owned::{step_references, Owned, Reference, ResourceKind, Standing};
pub use run::{Run, RunKind, RunOutcome, RunPause, RunStatus, RunnerWorkspace, StepStatus, WaitingTransition};
pub use workflow::{BrainAccess, ItemSource, WorkflowDefinition, WorkflowRef, CHAT_ORIGIN, CHAT_WORK};

/// Something stored whole under its id in one collection. Implementing this is
/// all a new definition type needs to be stored through
/// [`crate::ports::Repository`].
pub trait Document: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static {
    /// MongoDB collection name.
    const COLLECTION: &'static str;
    /// Singular name for messages: "agent", "workflow".
    const KIND: &'static str;

    fn id(&self) -> &str;
}
