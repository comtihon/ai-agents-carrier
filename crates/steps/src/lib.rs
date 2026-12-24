//! Built-in step types: everything that is not an agent, control flow or one
//! integration's own. One file per type; [`register`] builds them all.

pub mod approvals;
pub mod artifacts;
mod ask_context;
mod combined;
mod data;
mod data_source;
mod effects;
mod execute;
mod fields;
mod http_call;
mod human_approval;
mod llm;
mod mcp;
mod meta_llm;
pub mod notify;
mod outcome;
mod pubsub_publish;
mod python;
pub mod sandbox;
pub mod scripts;
mod slack;
mod storage;
mod template;
pub mod triggers;
mod workflow;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use carrier_core::ports::{
    CodingService, DataSources, DataStreams, KeyValueStore, LlmProvider, McpTools, Messaging, RunStarter,
    ServiceIdentity,
};
use carrier_core::step::StepType;
use carrier_net::HttpClient;

pub use ask_context::{parse_questions, AskContext};
pub use combined::CombinedDatasource;
pub use data::Data;
pub use data_source::DataSource;
pub use effects::{EffectKey, Effects};
pub use execute::{ConversationCleanup, Execute};
pub use http_call::HttpCall;
pub use human_approval::HumanApproval;
pub use llm::Llm;
pub use mcp::{text_of as mcp_result_text, Mcp};
pub use meta_llm::MetaLlm;
pub use pubsub_publish::{PubsubPublish, TopicPublisher};
pub use python::Python;
pub use slack::Chat;
pub use storage::Storage;
pub use workflow::SubWorkflow;

/// How much of a data source result steps read at once.
#[derive(Debug, Clone, Copy)]
pub struct StreamLimits {
    /// `STREAM_READ_ALL_MAX_BYTES`: the largest result loaded whole; 0 = any.
    pub read_all_max_bytes: u64,
    /// Defaults of an `llm` step's `map_reduce`.
    pub chunk_items: u64,
    pub chunk_bytes: u64,
    pub max_chunks: u64,
}

impl Default for StreamLimits {
    fn default() -> Self {
        Self { read_all_max_bytes: 8 * 1024 * 1024, chunk_items: 5000, chunk_bytes: 512 * 1024, max_chunks: 200 }
    }
}

impl StreamLimits {
    /// `None` = any size.
    fn read_all(&self) -> Option<u64> {
        Some(self.read_all_max_bytes).filter(|max| *max > 0)
    }
}

/// What the built-in step types are made of. `None` = not configured; steps
/// that need it say so when they run.
pub struct StepDeps {
    pub http: HttpClient,
    pub identity: Option<Arc<dyn ServiceIdentity>>,
    pub llms: Arc<dyn LlmProvider>,
    pub mcp: Arc<dyn McpTools>,
    pub chats: Vec<Arc<dyn Messaging>>,
    pub publisher: TopicPublisher,
    pub coding: Option<Arc<dyn CodingService>>,
    pub runs: Arc<dyn RunStarter>,
    /// Entries of workflows, the namespace being the workflow id.
    pub workflow_storage: Arc<dyn KeyValueStore>,
    /// Carrier's own values.
    pub key_values: Arc<dyn KeyValueStore>,
    pub sources: Arc<dyn DataSources>,
    pub streams: Arc<dyn DataStreams>,
    pub stream_limits: StreamLimits,
    pub artifacts: Option<Arc<artifacts::DataArtifacts>>,
    pub python: scripts::PythonRunner,
    pub approvals: Option<Arc<approvals::ApprovalService>>,
    pub notifier: Arc<notify::SuspensionNotifier>,
}

/// Every step type of this crate.
pub fn register(deps: &StepDeps) -> Vec<Arc<dyn StepType>> {
    let effects = Effects::new(Arc::clone(&deps.key_values));
    let (sources, streams) = (&deps.sources, &deps.streams);
    vec![
        Arc::new(triggers::CRON),
        Arc::new(triggers::HTTP),
        Arc::new(triggers::PUBSUB),
        Arc::new(Llm::new(Arc::clone(&deps.llms), Arc::clone(streams), deps.stream_limits)),
        Arc::new(Mcp::new(Arc::clone(&deps.mcp))),
        Arc::new(HttpCall::new(deps.http.clone(), deps.identity.clone())),
        Arc::new(Chat::new(deps.chats.clone(), effects.clone())),
        Arc::new(PubsubPublish::new(deps.publisher.clone(), effects.clone())),
        Arc::new(Execute::new(deps.coding.clone(), effects.clone())),
        Arc::new(SubWorkflow::new(Arc::clone(&deps.runs), effects.clone())),
        Arc::new(Storage::new(Arc::clone(&deps.workflow_storage))),
        Arc::new(Data::new(deps.artifacts.clone())),
        Arc::new(Python::new(deps.python.clone())),
        Arc::new(DataSource::new(Arc::clone(sources), deps.approvals.clone(), effects)),
        Arc::new(CombinedDatasource::new(
            Arc::clone(sources),
            Arc::clone(streams),
            deps.python.clone(),
            deps.stream_limits,
        )),
        Arc::new(HumanApproval::new(Arc::clone(&deps.notifier))),
        Arc::new(AskContext::new(Arc::clone(&deps.notifier) as _)),
    ]
}
