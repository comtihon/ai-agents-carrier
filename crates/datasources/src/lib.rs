//! Data sources: registered APIs whose operations workflows, agents and people
//! call by name, without seeing the credentials.

mod blob_streams;
mod compute;
mod credentials;
mod discovery;
mod executor;
mod jmes;
pub mod model;
mod paginate;
mod params;
pub mod records;
mod response;
mod risk;
mod sample;
pub mod service;
mod sheets;
mod source;
mod spec;
mod sql;
mod template;
#[cfg(test)]
mod testing;
mod text;
mod traffic;

pub use blob_streams::{BlobStreams, StreamSweep};
pub use compute::{ComputePolicy, Question};
pub use credentials::{
    CredentialPolicy, Credentials, GoogleAccess, SecretStorage, SecretVault, WorkspaceAccount, REDACTED_SECRET,
    WORKSPACE_SCOPES,
};
pub use discovery::{AuthStatus, Probe, UrlStatus, MAX_SPEC_BYTES};
pub use executor::{Executor, Output};
pub use risk::{is_destructive, operation_writes, risk_of, ChangeKind, DestructivePlan};
pub use sheets::{
    google_sheets_operations, google_sheets_template, header_fingerprint, library, Action, Cell, FileStatus,
    GoogleFiles, LibraryScript, NamedRange, PlanStatus, ResolvedFile, SheetProbe, SheetTab,
};
pub use spec::{ImportedOperation, SpecKind, Specification};
