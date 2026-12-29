//! Who a request comes from and what it may do.
//!
//! * People: [`Authenticator`] turns a bearer token into a
//!   [`carrier_core::model::Caller`] with the help of [`oidc`], [`policy`],
//!   [`login`] and [`directory`].
//! * Agents have no identity of their own: they hold signed [`grants`], bound
//!   to a machine or pod by [`identity`].
//! * Definitions: [`visibility`] holds the rules, [`access`] applies them to
//!   storage.
//! * [`settings`] is what super admins change for everybody at run time.
//! * Carrier towards others: [`service_identity`]; [`sealing`] keeps secrets
//!   encrypted in the database.

pub mod access;
pub mod approvals;
mod authenticate;
mod cache;
pub mod directory;
pub mod grants;
pub mod identity;
pub mod login;
pub mod oidc;
pub mod policy;
pub mod public_paths;
pub mod sealing;
pub mod service_identity;
pub mod settings;
pub mod teams;
pub mod visibility;

#[cfg(test)]
mod send_check;
#[cfg(test)]
mod testing;

pub use authenticate::{bearer, secrets_match, Authenticator};
