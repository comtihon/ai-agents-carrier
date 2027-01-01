//! GitHub: carrier as a GitHub App.
//!
//! [`GitHub`] holds the App's settings and connected installations;
//! [`Router`] turns webhook deliveries into runs and merges as the
//! [`policy`] says; the `github` and `github_trigger` step types let workflows
//! act on issues and pull requests and [`sync`] keeps branches up to date.
//! Housekeeping jobs start what a lost webhook, a failed run or a later conflict
//! left behind, and take back claims nobody works on.

mod agent_writes;
pub mod api;
mod app;
mod approval;
mod apps;
mod apps_admin;
mod base;
mod cards;
mod change;
mod check_logs;
mod code_changes;
mod config;
mod conflict;
pub mod events;
#[cfg(test)]
mod example_tests;
#[cfg(test)]
pub(crate) mod fixture;
mod followups;
mod forks;
mod gate;
mod git_access;
mod git_server;
pub mod installations;
mod limits;
pub mod manifest;
mod merge;
pub mod policy;
mod precedence;
mod pull_guard;
pub mod queue;
mod readiness;
mod reconcile;
mod reviews;
mod router;
pub mod settings;
mod setup;
pub mod setups;
mod stale;
mod steps;
mod sweep;
mod sync;
mod tokens;
mod unlabeled;
pub mod update_type;

pub(crate) use agent_writes::{forges_approval, is_known, refusal};
pub use api::{Installation as InstallationClient, Repo};
pub use apps_admin::{AppManifestRequest, AppRequest, AppView, AppsView};
pub(crate) use check_logs::CheckLogsTool;
pub use config::ExtraApp;
pub use git_server::git_server;
pub use installations::{GitHubInstallation, InstallationView};
pub use limits::{AppLimit, AppLimits};
pub use pull_guard::closed_pull_request;
pub use queue::MergeQueueJob;
pub use reconcile::ReconcileJob;
pub use router::{Accepted, Outcome, Router, RouterConfig};
pub use settings::{GitHub, GitHubDeployment, GitHubDeps, GitHubSettingsRequest};
pub use setup::{CreatedApp, SetupQuery, SetupStatus};
pub use stale::ReleaseClaimsJob;
pub use steps::{GitHubStep, GitHubTrigger};
pub use sweep::WaitChecksJob;
pub(crate) use sync::{AgentAccess, Called, MergePlan, Plan, ResolveTool, UploadTool};
pub use tokens::Permissions;
pub(crate) use tokens::NO_ACCESS;

/// Key-value namespace of deliveries, rule claims, install states and cursors.
const NAMESPACE: &str = "github_claims";
