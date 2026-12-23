//! JavaScript that maps what an identity provider puts into a token onto
//! carrier's roles, profile and teams.
//!
//! There is no login endpoint: the first request with a token is the login.

mod admin;
mod decision;
mod script;
mod service;
mod store;

pub use admin::{DryRun, DryRunResult, DryRunTeam, LoginScriptInfo, ScriptSource};
pub use decision::{LoginDecision, TeamDecision, TeamRef};
pub use script::LoginScript;
pub(crate) use service::effective_roles;
pub use service::{LoginConfig, LoginService};
pub use store::{LoginScriptStore, StoredLoginScript};

#[cfg(test)]
mod tests;
