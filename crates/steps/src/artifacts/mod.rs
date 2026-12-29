//! Data of a run that people can download: named by a `data` step, or any
//! data source result in the run's state.

mod download;
mod model;
mod service;

#[cfg(test)]
mod tests;

pub use download::Download;
pub use model::{ArtifactFormat, ArtifactOrigin, DataArtifact};
pub(crate) use service::Capture;
pub use service::{DataArtifacts, Delivery};
