//! Machines connected with acp-web-proxy.
//!
//! A machine carrier cannot reach keeps one control socket to carrier. For
//! every agent connection carrier asks for, it dials a data socket back, which
//! then carries ACP exactly as a pod's socket does.

mod availability;
mod control;
mod dial;
mod enrollment;
mod hub;
mod machines;
mod releases;
mod updates;
mod workspaces;

pub use control::RunnerSockets;
pub use dial::RunnerDial;
pub use enrollment::{Approval, Enrollments, NewEnrollment, Poll, RateLimit};
pub use hub::{CallError, RunnerHub};
pub use machines::{Machines, RunnerChange};
pub use releases::{ReleasePolicy, ReleaseWatch};
pub use updates::{ProxyUpdates, RunnerSetting};
pub use workspaces::{KeptDirectories, RunnerWorkspaces};

use std::collections::BTreeMap;

use carrier_core::ports::Repository;
use carrier_core::{Error, Result, Value};
use carrier_net::jws;
use chrono::{DateTime, Utc};

use crate::model::{AgentAuth, Runner, SignedIn};
use crate::text::clip;

/// Longest list of agents a machine may offer.
const MAX_AGENTS: usize = 32;

/// SHA-256 as lower-case hex, the form secrets are stored in.
pub fn hash(secret: &str) -> String {
    jws::sha256(secret).iter().map(|b| format!("{b:02x}")).collect()
}

/// Compares hashes of secrets; their timing says nothing about the secret.
pub fn matches(hashed: &str, secret: &str) -> bool {
    !hashed.is_empty() && hashed == hash(secret)
}

/// 256 random bits for a URL or a header.
pub fn random_secret() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| Error::internal("no randomness available"))?;
    Ok(jws::encode(bytes))
}

/// Agent names are parts of database paths.
fn is_agent_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn agent_names(value: &Value) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in value.as_array().into_iter().flatten().filter_map(Value::as_str) {
        if is_agent_name(name) && !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    names.truncate(MAX_AGENTS);
    names
}

/// The reported default when it is offered, else the first agent.
fn default_agent(value: &Value, agents: &[String]) -> Option<String> {
    let named = value.as_str().filter(|name| agents.iter().any(|a| a == name));
    named.map(str::to_owned).or_else(|| agents.first().cloned())
}

/// The logins a machine reports for the `agents` it offers. Of anything else it
/// says about them nothing is taken over.
fn agent_auth(value: &Value, agents: &[String]) -> BTreeMap<String, AgentAuth> {
    let now = Utc::now();
    let read = |said: &Value| AgentAuth {
        signed_in: match said["signed_in"].as_str() {
            Some("yes") => SignedIn::Yes,
            Some("no") => SignedIn::No,
            _ => SignedIn::Unknown,
        },
        checked_at: said["checked_at"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            // The machine's clock may be ahead.
            .map(|at| at.with_timezone(&Utc).min(now)),
    };
    let said = |name: &String| Some((name.clone(), read(value.get(name).filter(|said| said.is_object())?)));
    agents.iter().filter_map(said).collect()
}

fn reported(value: &Value, max: usize) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(|s| clip(s, max).to_owned())
}

/// A machine that has shown its credential. Only [`authenticate`] makes one:
/// what machines may do themselves takes it, so that no route can forget to
/// check.
#[derive(Debug, Clone)]
pub struct AuthenticatedRunner(Runner);

impl std::ops::Deref for AuthenticatedRunner {
    type Target = Runner;
    fn deref(&self) -> &Runner {
        &self.0
    }
}

/// The runner a `Bearer <runner id>.<secret>` header belongs to.
pub async fn authenticate(
    runners: &dyn Repository<Runner>,
    authorization: Option<&str>,
) -> Result<AuthenticatedRunner> {
    let refused = || Error::Unauthorized("Invalid runner credential".into());
    let token = bearer(authorization).ok_or_else(refused)?;
    let (id, secret) =
        token.split_once('.').filter(|(id, secret)| !id.is_empty() && !secret.is_empty()).ok_or_else(refused)?;
    let runner = runners.get(id).await?.ok_or_else(refused)?;
    if matches(&runner.secret_hash, secret) {
        Ok(AuthenticatedRunner(runner))
    } else {
        Err(refused())
    }
}

pub(crate) fn bearer(authorization: Option<&str>) -> Option<&str> {
    let (scheme, token) = authorization?.split_once(' ')?;
    Some(token.trim()).filter(|t| scheme.eq_ignore_ascii_case("bearer") && !t.is_empty())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proxy_tests;
