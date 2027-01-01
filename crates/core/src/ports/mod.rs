//! What the application needs from the outside world.
//!
//! Every trait is object safe and used as `Arc<dyn Trait>`. `carrier-store`
//! implements the persistence ports for MongoDB and in memory; both pass the
//! same conformance tests.

mod access;
mod agent;
mod coding;
mod execution;
mod identity;
mod lifecycle;
mod llm;
mod metering;
mod notify;
mod publish;
mod scripts;
mod store;
mod streams;

pub use access::AccessPolicy;
pub use agent::{AgentOutput, AgentRuntime, AgentTask, Launched};
pub use coding::{CodingPace, CodingService, CodingTask};
pub use execution::{
    AgentChoice, DataSourceCall, DataSources, MaintenanceJob, McpTools, Messaging, OperationInfo, RunStarter,
    ScriptOutput, ScriptRequest, ScriptRunner, ScriptWorkspace, SecretSource, StartRun,
};
pub use identity::{ServiceIdentity, WorkspaceArchives};
pub use lifecycle::{RunListener, RunResumer};
pub use llm::{
    ChatEvent, ChatMessage, ChatRequest, ChatResponse, ChatRole, ChatStream, Llm, LlmProvider, ToolCall, ToolSpec,
    Usage,
};
pub use metering::{team_of_run, NoUsageLog, UsageCount, UsageKey, UsageKind, UsageLog, UsageRecord};
pub use notify::{ChatAddon, Notifier, Suspension, NOT_SENT};
pub use publish::{full_topic, glob_match, PublishRequest, PublishSpec, Publisher, TopicPolicy};
pub use scripts::{InlineScript, ScriptCapture};
pub use store::{
    BlobStore, ByteStream, KeyValueStore, Lease, LeaseInfo, LeaseStore, Repository, RunFilter, RunGroup, RunStore,
    RunSummary, SignedMethod, Versioned,
};
pub use streams::{DataStreams, RecordStream, StreamOrigin, StreamRetention};
