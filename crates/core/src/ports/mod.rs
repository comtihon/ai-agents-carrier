//! What the application needs from the outside world.
//!
//! Every trait is object safe and used as `Arc<dyn Trait>`. `carrier-store`
//! implements the persistence ports for MongoDB and in memory; both pass the
//! same conformance tests.

mod agent;
mod execution;
mod llm;
mod store;

pub use agent::{AgentOutput, AgentRuntime, AgentTask, Launched};
pub use execution::{DataSourceCall, DataSources, MaintenanceJob, McpTools, Messaging, RunStarter, ScriptRequest, ScriptRunner, SecretSource, StartRun};
pub use llm::{ChatMessage, ChatRequest, ChatResponse, ChatRole, Llm, LlmProvider, ToolCall, ToolSpec, Usage};
pub use store::{BlobStore, ByteStream, KeyValueStore, Lease, LeaseStore, Repository, RunFilter, RunGroup, RunStore, RunSummary};
