//! The credential broker: agents reach credentialed services through carrier
//! with nothing but a grant for one run.
//!
//! Every request needs a grant that is valid and not revoked, from the machine
//! or pod it is bound to, and leaves one `broker_audit` line: who, what and
//! the outcome, never arguments or bodies.

mod llm;
mod tools;
mod uploads;

use std::sync::Arc;

use carrier_auth::grants::{AgentGrant, GrantAuthority};
use carrier_auth::identity::{Presented, SenderCheck};
use carrier_core::{json, Error, Result, Value};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

pub use llm::{Forwarded, LlmProxy, LlmRefusal, LlmRequest};
pub use tools::{GitCredentials, McpBroker, McpSession};
pub use uploads::{Upload, UPLOAD_LIMIT, UPLOAD_PATH, UPLOAD_WINDOW};

const UNAUTHORIZED: &str = "Missing or invalid Authorization header";
const FORBIDDEN: &str = "Not authorized to access this service";
/// What [`SenderCheck`] calls a sender it could not verify.
const UNVERIFIED: &str = "unverified";

/// The parts of a request that say who sent it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sender<'a> {
    /// HTTP method.
    pub method: &'a str,
    /// The URL the client addressed; see [`carrier_auth::identity::public_url`].
    pub url: &'a str,
    /// `Authorization`.
    pub authorization: Option<&'a str>,
    /// `X-Api-Key`: where Anthropic's SDK puts the grant.
    pub api_key: Option<&'a str>,
    /// [`carrier_auth::identity::POD_TOKEN_HEADER`].
    pub pod_token: Option<&'a str>,
    /// [`carrier_auth::identity::PROOF_HEADER`].
    pub proof: Option<&'a str>,
}

impl<'a> Sender<'a> {
    fn token(&self) -> Option<&'a str> {
        let bearer = self.authorization.and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(token.trim())
        });
        bearer.or(self.api_key.map(str::trim)).filter(|token| !token.is_empty())
    }
}

/// Checks grants for both proxies.
#[derive(Clone)]
pub struct Gate {
    grants: Arc<GrantAuthority>,
    senders: Arc<SenderCheck>,
}

/// A sender that was let in.
#[derive(Clone, Serialize, Deserialize)]
struct Admitted {
    grant: AgentGrant,
    identity: String,
}

/// Whether the grant covers what the request is for.
type Covers<'a> = &'a (dyn Fn(&AgentGrant) -> bool + Sync);

impl Gate {
    /// A gate; `senders` says whether unbound grants are accepted.
    pub fn new(grants: Arc<GrantAuthority>, senders: Arc<SenderCheck>) -> Self {
        Self { grants, senders }
    }

    /// [`Error::Unauthorized`] without a valid grant, [`Error::Forbidden`]
    /// when it does not cover `target` or comes from somebody else.
    async fn admit(
        &self,
        kind: &'static str,
        target: &str,
        sender: &Sender<'_>,
        covers: Covers<'_>,
        not_covered: &str,
    ) -> Result<Admitted> {
        let audit = Audit::new(kind, target);
        let unauthorized = || Error::Unauthorized(UNAUTHORIZED.into());
        let forbidden = || Error::Forbidden(FORBIDDEN.into());
        let token = sender.token().filter(|token| GrantAuthority::looks_like(token)).ok_or_else(unauthorized)?;
        let grant = self.grants.verify(token).await.map_err(|error| {
            audit.log(None, "-", &format!("rejected: {error}"), None);
            unauthorized()
        })?;
        let mut admitted = Admitted { grant, identity: String::new() };
        if !covers(&admitted.grant) {
            audit.log(Some(&admitted), "-", not_covered, None);
            return Err(forbidden());
        }
        let presented = Presented {
            token,
            method: sender.method,
            url: sender.url,
            pod_token: sender.pod_token,
            proof: sender.proof,
        };
        admitted.identity = match self.senders.check(&admitted.grant.cnf, presented).await {
            Ok(identity) => identity,
            Err(error) => {
                audit.log(Some(&admitted), "-", &format!("identity: {error}"), None);
                return Err(forbidden());
            }
        };
        Ok(admitted)
    }
}

/// One `broker_audit` line about one request.
struct Audit<'a> {
    kind: &'static str,
    target: &'a str,
    started: Instant,
}

impl<'a> Audit<'a> {
    fn new(kind: &'static str, target: &'a str) -> Self {
        Self { kind, target, started: Instant::now() }
    }

    /// The line of a write that carrier made as the GitHub App `app` instead
    /// of with the agent's token.
    fn record_as(&self, app: &str, sender: &Admitted, item: &str, outcome: &str) -> Value {
        let mut record = self.record(Some(sender), item, outcome, None);
        record["app"] = json!(app);
        record
    }

    fn log(&self, sender: Option<&Admitted>, item: &str, outcome: &str, status: Option<u16>) {
        tracing::info!("broker_audit {}", self.record(sender, item, outcome, status));
    }

    fn record(&self, sender: Option<&Admitted>, item: &str, outcome: &str, status: Option<u16>) -> Value {
        let grant = sender.map(|s| &s.grant);
        let mut record = json!({
            "kind": self.kind,
            "run_id": grant.map(|g| &g.run_id),
            "scope": grant.map(|g| &g.scope),
            "agent_id": grant.map(|g| &g.agent_id),
            "grant": grant.map(|g| g.jti.chars().take(12).collect::<String>()),
            "identity": sender.map(|s| &s.identity).filter(|i| !i.is_empty()),
            "target": self.target,
            "item": item,
            "outcome": outcome,
            "duration_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        if let Some(status) = status {
            record["status"] = json!(status);
        }
        record
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod upload_tests;
