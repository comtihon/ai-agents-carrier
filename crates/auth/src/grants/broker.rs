//! Run-bound grants for carrier's credential brokers (`/mcp/proxy/`,
//! `/llm-proxy/`): the only credential an agent holds.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::{glob_match, Repository};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_net::gcp::GcpClient;
use carrier_net::jws::{self, Jws, VerifyingKey};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use super::revocation::{GrantRevocation, Revocations};

const TYP: &str = "carrier-grant+jwt";
const ISSUER: &str = "carrier";

/// What the agent of one step attempt may do through the brokers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentGrant {
    /// 2 when the grant narrows anything version 1 cannot express, so that a
    /// verifier that does not know the narrowing refuses the grant instead of
    /// ignoring it. Set when minted.
    pub v: u32,
    /// Set when minted.
    pub jti: String,
    pub run_id: String,
    /// The attempt's task key.
    pub scope: String,
    pub agent_id: String,
    pub workflow_id: String,
    /// MCP server to the globs of its tools.
    pub mcp: BTreeMap<String, Vec<String>>,
    /// Further glob lists per server; a tool must match one of each.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_layers: BTreeMap<String, Vec<Vec<String>>>,
    /// Options carrier applies upstream: `repositories`, `permissions`,
    /// `git_read`.
    pub mcp_opts: BTreeMap<String, Object>,
    /// LLM provider to the globs of its models.
    pub llm: BTreeMap<String, Vec<String>>,
    /// See [`super::Envelope::cnf`].
    pub cnf: Object,
    pub iat: i64,
    pub exp: i64,
}

fn any_match(globs: &[String], name: &str) -> bool {
    globs.iter().any(|glob| glob_match(glob, name))
}

impl AgentGrant {
    pub fn tool_allowed(&self, server: &str, tool: &str) -> bool {
        self.mcp.get(server).is_some_and(|globs| any_match(globs, tool))
            && self.mcp_layers.get(server).is_none_or(|layers| layers.iter().all(|layer| any_match(layer, tool)))
    }

    pub fn model_allowed(&self, provider: &str, model: &str) -> bool {
        self.llm.get(provider).is_some_and(|globs| any_match(globs, model))
    }

    fn narrowed(&self) -> bool {
        self.mcp_layers.values().any(|layers| !layers.is_empty())
            || self
                .mcp_opts
                .values()
                .any(|opts| opts.contains_key("permissions") || opts.get("git_read") == Some(&Value::Bool(false)))
    }
}

/// What signs agent grants.
pub enum GrantKey {
    /// An EC P-256 key version in Cloud KMS: the private key is never in
    /// carrier's memory.
    Kms { client: GcpClient, key_version: String },
    /// A shared secret, for deployments without KMS.
    Hmac(String),
}

/// Mints, verifies and revokes [`AgentGrant`]s.
pub struct GrantAuthority {
    key: Option<GrantKey>,
    verifying: OnceCell<VerifyingKey>,
    max_ttl: Duration,
    revocations: Revocations,
}

fn refused(why: &str) -> Error {
    Error::Unauthorized(why.to_owned())
}

impl GrantAuthority {
    /// `None` as `key`: nothing can be minted or verified. `max_ttl` caps the
    /// lifetime of every grant.
    pub fn new(key: Option<GrantKey>, max_ttl: Duration, revoked: Arc<dyn Repository<GrantRevocation>>) -> Self {
        let key = key.filter(|key| match key {
            GrantKey::Hmac(secret) => !secret.trim().is_empty(),
            GrantKey::Kms { .. } => true,
        });
        // Longer than any grant lives, so a revocation never ends first.
        let revocations = Revocations::new(revoked, max_ttl + Duration::from_secs(3600));
        Self { key, verifying: OnceCell::new(), max_ttl, revocations }
    }

    /// Whether a key is configured.
    pub fn configured(&self) -> bool {
        self.key.is_some()
    }

    fn key(&self) -> Result<&GrantKey> {
        self.key.as_ref().ok_or_else(|| {
            Error::Unavailable("no grant signing key (AGENT_GRANT_KMS_KEY_VERSION / AGENT_GRANT_SIGNING_KEY)".into())
        })
    }

    /// Sign `grant` for `ttl`, or as long as allowed.
    pub async fn mint(&self, mut grant: AgentGrant, ttl: Option<Duration>) -> Result<String> {
        let ttl = ttl.map_or(self.max_ttl, |t| t.min(self.max_ttl)).max(Duration::from_secs(1));
        grant.v = if grant.narrowed() { 2 } else { 1 };
        if grant.jti.is_empty() {
            grant.jti = uuid::Uuid::new_v4().simple().to_string();
        }
        grant.iat = Utc::now().timestamp();
        grant.exp = grant.iat + i64::try_from(ttl.as_secs()).map_err(Error::internal)?;
        let mut claims = serde_json::to_value(&grant).map_err(Error::internal)?;
        claims["iss"] = ISSUER.into();
        match self.key()? {
            GrantKey::Hmac(secret) => {
                let secret = secret.trim().as_bytes();
                let kid: String = jws::sha256(secret).iter().take(4).map(|b| format!("{b:02x}")).collect();
                let header = json!({"alg": "HS256", "kid": format!("hmac-{kid}"), "typ": TYP});
                let input = jws::signing_input(&header, &claims);
                let signature = jws::hmac_sha256(secret, input.as_bytes());
                Ok(jws::attach(&input, &signature))
            }
            GrantKey::Kms { client, key_version } => {
                let header = json!({"alg": "ES256", "kid": key_version, "typ": TYP});
                let input = jws::signing_input(&header, &claims);
                let der = client.sign_sha256(key_version, &jws::sha256(&input)).await?;
                let signature = jws::p256_der_to_fixed(&der)
                    .ok_or_else(|| Error::Upstream("Cloud KMS returned an unreadable signature".into()))?;
                Ok(jws::attach(&input, &signature))
            }
        }
    }

    async fn verifying_key(&self) -> Result<&VerifyingKey> {
        let key = self.key()?;
        let load = || async {
            match key {
                GrantKey::Hmac(secret) => Ok(VerifyingKey::hmac(secret.trim())),
                GrantKey::Kms { client, key_version } => {
                    let pem = client.public_key_pem(key_version).await?;
                    VerifyingKey::p256_from_pem(&pem)
                        .ok_or_else(|| Error::Internal(format!("'{key_version}' is not an EC P-256 key")))
                }
            }
        };
        self.verifying.get_or_try_init(load).await
    }

    /// Whether `token` claims to be an agent grant.
    pub fn looks_like(token: &str) -> bool {
        Jws::parse(token).is_some_and(|t| t.header_str("typ") == Some(TYP))
    }

    /// The grant `token` carries. [`Error::Unauthorized`] for anything that is
    /// not a valid, unrevoked grant of this deployment.
    pub async fn verify(&self, token: &str) -> Result<AgentGrant> {
        let key = self.verifying_key().await?;
        let token = Jws::parse(token).ok_or_else(|| refused("not a grant"))?;
        if token.header_str("typ") != Some(TYP) {
            return Err(refused("not a grant of this deployment"));
        }
        let claims = token.verify(key).ok_or_else(|| refused("invalid grant (bad signature)"))?;
        if claims.get("iss").and_then(Value::as_str) != Some(ISSUER) {
            return Err(refused("invalid grant (wrong issuer)"));
        }
        let grant: AgentGrant =
            serde_json::from_value(claims.into()).map_err(|_| refused("grant payload does not match the schema"))?;
        if !matches!(grant.v, 1 | 2) {
            return Err(refused("unsupported grant version"));
        }
        self.still_valid(&grant).await?;
        Ok(grant)
    }

    /// Whether a grant that was verified before has neither expired nor been
    /// revoked since; else [`Error::Unauthorized`].
    pub async fn still_valid(&self, grant: &AgentGrant) -> Result<()> {
        if grant.jti.is_empty() || grant.iat == 0 || grant.exp <= Utc::now().timestamp() {
            return Err(refused("invalid grant (expired)"));
        }
        if self.revocations.any_revoked(grant).await {
            return Err(refused("grant revoked"));
        }
        Ok(())
    }

    /// End the grants of one step attempt now.
    pub async fn revoke_scope(&self, scope: &str) -> Result<()> {
        self.revocations.revoke("scope", scope).await
    }

    /// End every grant of a run now.
    pub async fn revoke_run(&self, run_id: &str) -> Result<()> {
        self.revocations.revoke("run", run_id).await
    }
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod tests;
