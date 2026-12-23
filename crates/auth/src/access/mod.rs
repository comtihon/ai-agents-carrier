//! Access to stored definitions: scoped storage, reference checks, grants.

mod catalog;
mod scoped;
mod sharing;

pub use catalog::{operation_denied, Catalog, Resource};
pub use scoped::{CallerFields, ScopeRequest, Scoped};
pub use sharing::{Candidates, GrantRequest, UserCandidate, WorkflowCandidate};

#[cfg(test)]
mod tests;
