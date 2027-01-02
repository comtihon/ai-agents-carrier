//! The settings super admins change at run time, see
//! [`carrier_auth::settings`].

mod agents;
mod chat;
mod library;
mod llm;

pub use agents::{clean as clean_roles, AgentSettings, ROLE_CHARS};
pub use chat::{Caps, ChatCheck, ChatSettings, Engine, Period, Price, TeamRules, UserRules, WorkRules};
pub use library::{LibraryCheck, LibrarySettings};
pub use llm::LlmChoice;
