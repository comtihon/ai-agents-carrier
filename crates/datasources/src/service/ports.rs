use async_trait::async_trait;

use carrier_core::model::Caller;
use carrier_core::ports::OperationInfo;
use carrier_core::{Object, Result};

use crate::risk::DestructivePlan;
use crate::sheets::LibraryScript;

/// A destructive call outside a workflow step that needs, or got, a decision.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub source_id: String,
    pub operation: String,
    pub info: OperationInfo,
    pub params: Object,
    pub plan: DestructivePlan,
    /// Empty when nobody's run is behind the call.
    pub workflow_id: String,
    pub run_id: String,
    pub agent_id: String,
}

/// How a held call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub case_id: String,
    pub approved: bool,
    /// Wire name of the case's status: `approved`, `rejected`, `expired`, ….
    pub status: String,
    pub reason: String,
}

/// The approval service, for calls that cannot suspend a run.
#[async_trait]
pub trait Approvals: Send + Sync {
    /// Open a case and wait for its decision, including the time in which an
    /// automatic one can be vetoed. A tool call is one HTTP request with an
    /// agent on the other end, so there is nothing to suspend.
    async fn ask(&self, request: ApprovalRequest) -> Result<Verdict>;
    /// Write down a call its caller has confirmed after seeing what it affects.
    async fn record_confirmed(&self, request: ApprovalRequest, by: &Caller) -> Result<()>;
}

/// The script library, which offers the sheet functions to workflow steps.
#[async_trait]
pub trait ScriptShelf: Send + Sync {
    /// Create the script, or replace it when its code or description differs.
    async fn put(&self, script: LibraryScript) -> Result<()>;
}

/// Told after every change, so that MCP clients drop their list of tools.
#[async_trait]
pub trait SourceListener: Send + Sync {
    async fn sources_changed(&self) -> Result<()>;
}
