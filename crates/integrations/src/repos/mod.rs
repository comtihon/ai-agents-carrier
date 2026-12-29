//! Definition repositories: git repositories carrier keeps agents, workflows,
//! runtime pools and runners in step with. See `docs/definition-repos.md`.
//!
//! A sync fetches one commit without ever checking it out ([`git`]), turns its
//! files into items ([`parser`]) and applies them ([`apply`]). An edit of an
//! item from a read-write repository is pushed before carrier stores it
//! ([`write_back`]).
//!
//! A repository that takes items from carrier works the other way round:
//! carrier stores a change at once, and the next sync ([`exchange`]) brings
//! both sides in line.

mod admin;
mod apply;
mod auth;
mod document;
mod exchange;
mod export;
mod git;
mod leak;
mod local;
mod model;
mod parser;
mod record;
mod restore;
mod review;
mod service;
mod state;
mod target;
#[cfg(test)]
mod tests;
mod write_back;

pub use admin::{AuthView, CreatedRepo, DeletedRepo, HeldAs, RepoView, RunnerView, WebhookAccepted, WebhookSecret};
pub use apply::{ItemFollower, Items};
pub use auth::{AuthInput, RepoInput, RepoSecretInput, WebhookProof};
pub use document::{RepoItem, Sourced};
pub use model::{
    AuthKind, DefinitionRepo, HeldDeletions, ItemProblem, RepoAuth, RepoMode, RepoProblem, RepoSecret, RepoStatus,
    RunnerKey, SourceOfTruth, SyncState,
};
pub use record::{ItemChange, ItemRecord, Trouble, TroubleKind};
pub use restore::{RestoreAction, RestoreItem, RestorePreview, RestoreRequest, Restored};
pub use review::{ConflictView, Keep};
pub use service::{DefinitionRepos, ReposConfig, ReposDeps, SyncReposJob};
pub use state::{BackupOverview, BackupState, ItemBackup, RepoObserver};
pub use write_back::refuse_managed;
