//! Definition repositories: git repositories carrier keeps agents, workflows,
//! runtime pools and runners in step with. See `docs/definition-repos.md`.
//!
//! A sync fetches one commit without ever checking it out ([`git`]), turns its
//! files into items ([`parser`]) and applies them ([`apply`]). An edit of an
//! item from a read-write repository is pushed before carrier stores it
//! ([`write_back`]).

mod admin;
mod apply;
mod auth;
mod document;
mod git;
mod model;
mod parser;
mod service;
mod target;
#[cfg(test)]
mod tests;
mod write_back;

pub use admin::{AuthView, CreatedRepo, DeletedRepo, HeldAs, RepoView, RunnerView, WebhookAccepted, WebhookSecret};
pub use apply::{ItemFollower, Items};
pub use auth::{AuthInput, RepoInput, RepoSecretInput, WebhookProof};
pub use document::{RepoItem, Sourced};
pub use model::{
    AuthKind, DefinitionRepo, RepoAuth, RepoMode, RepoProblem, RepoSecret, RepoStatus, RunnerKey, SyncState,
};
pub use service::{DefinitionRepos, ReposConfig, ReposDeps, SyncReposJob};
pub use write_back::refuse_managed;
