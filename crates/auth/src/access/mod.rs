//! Access to stored definitions: scoped storage, reference checks, grants.

mod catalog;
mod kept;
mod scoped;
mod sharing;
mod written_back;

pub use catalog::{operation_denied, Catalog, ChangeObserver, Resource};
pub use scoped::{team_to_share, CallerFields, ScopeRequest, Scoped};
pub use sharing::{Candidates, GrantRequest, UserCandidate, WorkflowCandidate};
pub use written_back::Checked;

#[cfg(test)]
mod tests;
