//! The agent step, in layers: [`AgentStep`] turns results into what the graph
//! understands, [`QueuedExecutor`] waits for quota, [`AgentExecutor`] gives an
//! agent its task and reads the answer. A dynamic step uses the lower two.

mod config;
mod executor;
mod metering;
mod node;
mod quota;
mod task;

pub use config::AgentConfig;
pub use executor::{AgentCall, AgentExecutor, Answer, Origin, Provisions, WorkflowScope};
pub use node::AgentStep;
pub use quota::{Queued, QueuedExecutor};
pub use task::new_task_id;

#[cfg(test)]
mod tests;
