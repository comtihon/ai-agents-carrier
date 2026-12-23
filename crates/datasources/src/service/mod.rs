//! What the REST routes and MCP tools of data sources do. Each function is one
//! use case; the caller is explicit, and access is decided here and in
//! `carrier-auth`, never by the surface.

mod agent_tools;
mod bindings;
mod discover;
mod lifecycle;
mod manage;
mod ports;
mod sources;
mod status;
#[cfg(test)]
mod tests;
mod trial;
mod view;
mod workflow;

use std::sync::Arc;

use carrier_auth::access::{Catalog, ScopeRequest, Scoped};
use carrier_auth::directory::Directory;
use carrier_core::model::{Caller, Permission};
use carrier_core::ports::{LlmProvider, OperationInfo, Repository};
use carrier_core::{Error, Result};
use carrier_net::HttpClient;

pub use self::agent_tools::{AgentTools, ToolAnswer};
pub use self::bindings::{BindingPreview, BindingView, FailedPreview, PreviewInput, ReadPreview, WritePreview};
pub use self::discover::{SheetProbeReply, SheetProbeRequest};
pub use self::lifecycle::{CodeView, CompileReply, CompileRequest, LifecycleReply};
pub use self::manage::Extended;
pub use self::ports::{ApprovalRequest, Approvals, ScriptShelf, SourceListener, Verdict};
pub use self::sources::{CreateSource, UpdateSource};
pub use self::status::{CodeStatus, ComputeStatus, GoldenStatus};
pub use self::trial::{ConfirmationNeeded, TrialReply, TrialRequest};
pub use self::view::{OperationSummary, SourceSummary};
pub use self::workflow::WorkflowSources;
use crate::credentials::Credentials;
use crate::executor::Executor;
use crate::model::{DataSourceDefinition, OperationDefinition, ParamType, SheetBinding};
use crate::risk::is_destructive;
use crate::sheets::GoogleFiles;

/// The model that suggests mappings: `META_LLM_PROVIDER` / `META_LLM_MODEL`.
#[derive(Debug, Clone, Default)]
pub struct MappingModel {
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// What [`DataSourceService`] works with.
#[derive(Clone)]
pub struct ServiceParts {
    pub stored: Arc<dyn Repository<DataSourceDefinition>>,
    /// Must include data sources and workflows.
    pub catalog: Arc<Catalog>,
    /// For the names of teams.
    pub directory: Option<Arc<Directory>>,
    pub executor: Executor,
    pub client: HttpClient,
    pub credentials: Arc<Credentials>,
    pub llms: Arc<dyn LlmProvider>,
    pub mapping_model: MappingModel,
    /// `None` = approvals are switched off.
    pub approvals: Option<Arc<dyn Approvals>>,
    pub shelf: Option<Arc<dyn ScriptShelf>>,
    pub listener: Option<Arc<dyn SourceListener>>,
}

/// Data sources as people and management tools use them.
#[derive(Clone)]
pub struct DataSourceService {
    parts: ServiceParts,
    scoped: Scoped<DataSourceDefinition>,
    files: GoogleFiles,
}

impl DataSourceService {
    pub fn new(parts: ServiceParts) -> Self {
        let scoped = Scoped::new(Arc::clone(&parts.stored), Arc::clone(&parts.catalog));
        let files = GoogleFiles::new(parts.client.clone(), Arc::clone(&parts.credentials));
        Self { parts, scoped, files }
    }

    /// Stored definitions under access control, also for their grants.
    pub fn scoped(&self) -> &Scoped<DataSourceDefinition> {
        &self.scoped
    }

    /// Save a changed definition and tell everyone who caches tools.
    async fn save(&self, caller: &Caller, source: DataSourceDefinition, scope: &ScopeRequest) -> Result<DataSourceDefinition> {
        let saved = self.scoped.update(caller, source, scope).await?;
        self.changed().await;
        Ok(saved)
    }

    /// The definition is stored already, so a failure here is only logged.
    async fn changed(&self) {
        if let Some(listener) = &self.parts.listener {
            if let Err(error) = listener.sources_changed().await {
                tracing::warn!(%error, "cannot refresh the tools of data sources");
            }
        }
    }
}

/// A source names a URL and the credential the backend sends there: whoever
/// writes one can have the credential sent anywhere.
fn require_admin(caller: &Caller) -> Result<()> {
    if caller.has(Permission::Admin) {
        return Ok(());
    }
    Err(Error::Forbidden("Creating or changing a data source requires admin permission.".into()))
}

fn binding_of<'a>(source: &'a DataSourceDefinition, name: &str) -> Result<&'a SheetBinding> {
    source.binding(name).ok_or_else(|| Error::NotFound(format!("Binding '{name}' not found on '{}'", source.id)))
}

fn describe(source: &DataSourceDefinition, op: &OperationDefinition) -> OperationInfo {
    let arrays = op.params.iter().filter(|p| p.kind == ParamType::Array);
    OperationInfo {
        source_name: source.display_name().to_owned(),
        method: op.verb(),
        destructive: is_destructive(source, op),
        generated_write: source.binding(&op.name).is_some_and(SheetBinding::is_generated_write),
        array_params: arrays.map(|p| p.name.clone()).collect(),
        max_result_bytes: source.byte_limit(),
    }
}
