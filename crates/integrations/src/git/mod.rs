//! Proposed changes, whatever git host they are on: the `git` step type.
//!
//! A [`GitHost`] says what is there. What agents get to read of it is made
//! here and the same for each.

mod files;
mod host;
mod page;
mod read_change;
mod skip;
mod steps;
#[cfg(test)]
mod tests;

pub use host::{Change, FileDiff, Gap, GitHost, Now, Review, State, Wanted};
pub use steps::GitStep;
