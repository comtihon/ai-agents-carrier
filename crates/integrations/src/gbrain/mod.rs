//! gbrain, the shared company memory: carrier's own calls, the brains of
//! single teams, the tools agents get instead of the credential, and carrier
//! as the executor of gbrain's maintenance.

mod brain;
mod brains;
mod bridge;
mod client;
mod events;
mod jobs;
mod maintenance;
mod settings;
mod steps;
mod turns;

pub use brain::{Brain, BrainSettingsRequest, BrainView};
pub use brains::{BrainDeps, BrainInfo, BrainRef, Brains, BrainsConfig};
pub use bridge::{reads_memory, BrainSession};
pub use client::{BrainCall, BrainClient, BrainError};
pub use events::{BrainEvents, PollEventsJob, WakeAccepted, WakeHeaders};
pub use jobs::{ServerJob, ServerJobRequest, ServerJobs, ServerJobsDeps, ServerJobsView};
pub use settings::{AuthRequest, AuthType, BrainAuth, BrainDeployment, OAuthClient, TokenAuthMethod};
pub use steps::{BrainCallStep, BrainMaintenanceStep, BrainNextItemStep, GBRAIN_TRIGGER, STEP_TYPES};

/// Namespace of this integration's keys in the key-value store.
const NAMESPACE: &str = "gbrain";

#[cfg(test)]
mod jobs_tests;
#[cfg(test)]
mod pack_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod turns_tests;
