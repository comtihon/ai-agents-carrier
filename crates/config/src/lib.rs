//! Settings and secrets from the environment.
//!
//! Only `carrier-server` depends on this crate; every other crate takes its
//! own typed configuration. Startup is:
//!
//! 1. [`environment`] merges the `.env` file and the process environment;
//! 2. [`Secrets::new`] reads which names live in Secret Manager;
//! 3. [`Secrets::settings`] fetches those and parses everything into one
//!    [`Settings`], or reports every problem at once.
//!
//! A secret in [`Settings`] is the value as of startup. Code that must follow
//! a rotation asks the [`Secrets`] (a [`carrier_core::ports::SecretSource`])
//! by name each time instead.

mod env;
mod reader;
mod secrets;
pub mod settings;

pub use carrier_core::secret::Secret;
pub use env::{environment, Vars};
pub use secrets::{FetchSecret, SecretRef, Secrets};
pub use settings::Settings;
