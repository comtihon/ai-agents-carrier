//! The settings super admins change at run time, see
//! [`carrier_auth::settings`].

mod agents;
mod library;
mod llm;

pub use agents::{clean as clean_roles, AgentSettings, ROLE_CHARS};
pub use library::{LibraryCheck, LibrarySettings};
pub use llm::LlmChoice;
