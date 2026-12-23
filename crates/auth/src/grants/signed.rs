//! The stateless `<prefix>.<base64url JSON>.<base64url HMAC-SHA256>` tokens
//! agents get for carrier's own endpoints.
//!
//! A token is a capability: it names what its holder may do, never a secret.
//! It cannot be taken back before `expires_at`, so its lifetime is the
//! revocation window. Verification fails closed: whatever cannot be vouched
//! for is `None`, with the reason in the log only.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::Duration;

use carrier_core::{Object, Value};
use carrier_net::jws;
use chrono::Utc;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// What every kind of grant carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Envelope {
    pub version: u32,
    pub run_id: String,
    pub agent_id: String,
    /// The agent identity the grant is bound to; empty = whoever holds it.
    /// Checked by [`crate::identity::SenderCheck`].
    pub cnf: Object,
    /// Unix seconds. 0 at minting = now plus the lifetime; a token without it
    /// is refused.
    pub expires_at: i64,
}

impl Default for Envelope {
    fn default() -> Self {
        Self { version: 1, run_id: String::new(), agent_id: String::new(), cnf: Object::new(), expires_at: 0 }
    }
}

/// A kind of grant.
///
/// The signature covers the payload only, not the prefix, and the kinds may be
/// signed with the same key. So each kind has one field that it requires and
/// no other kind has; without it, a relabelled token would verify.
pub trait SignedGrant: Serialize + DeserializeOwned {
    const PREFIX: &'static str;
    /// For log lines.
    const LABEL: &'static str;

    fn envelope(&self) -> &Envelope;
    fn envelope_mut(&mut self) -> &mut Envelope;

    /// Whether `token` claims to be of this kind; says nothing of validity.
    fn looks_like(token: &str) -> bool {
        token.strip_prefix(Self::PREFIX).is_some_and(|rest| rest.starts_with('.')) && token.matches('.').count() == 2
    }

    /// The signed token, valid for `ttl` unless the grant has an expiry
    /// already. `None` without a key: then the agent gets nothing.
    fn mint(mut self, key: Option<&str>, ttl: Duration) -> Option<String> {
        let Some(key) = usable(key) else {
            tracing::warn!("cannot mint a {}: no signing key is configured", Self::LABEL);
            return None;
        };
        let envelope = self.envelope_mut();
        if envelope.expires_at == 0 {
            envelope.expires_at = Utc::now().timestamp() + i64::try_from(ttl.as_secs().max(1)).unwrap_or(i64::MAX / 2);
        }
        let payload = serde_json::to_value(&self).ok()?;
        let body = jws::encode(canonical_json(&payload));
        let signature = jws::encode(jws::hmac_sha256(key.as_bytes(), body.as_bytes()));
        Some(format!("{}.{body}.{signature}", Self::PREFIX))
    }

    /// The grant `token` carries, if it is valid now.
    fn verify(token: &str, key: Option<&str>) -> Option<Self> {
        let key = usable(key)?;
        if !Self::looks_like(token) {
            return None;
        }
        let refused = |why: &str| tracing::warn!("{} rejected: {why}", Self::LABEL);
        let (body, signature) = token[Self::PREFIX.len() + 1..].split_once('.')?;
        // The signature covers the encoded body, so nothing depends on how
        // the JSON was written.
        let valid =
            jws::decode(signature).is_some_and(|tag| jws::hmac_sha256_matches(key.as_bytes(), body.as_bytes(), &tag));
        if !valid {
            refused("bad signature");
            return None;
        }
        let grant = jws::decode(body).and_then(|json| serde_json::from_slice::<Self>(&json).ok());
        let Some(grant) = grant else {
            refused("payload does not match the schema");
            return None;
        };
        let envelope = grant.envelope();
        if envelope.version != 1 {
            refused("unsupported version");
            return None;
        }
        if envelope.expires_at <= Utc::now().timestamp() {
            refused(&format!("missing or elapsed expiry (run '{}')", envelope.run_id));
            return None;
        }
        Some(grant)
    }
}

fn usable(key: Option<&str>) -> Option<&str> {
    key.map(str::trim).filter(|k| !k.is_empty())
}

/// Sorted keys, no spaces, ASCII only: the form other carrier versions sign.
fn canonical_json(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(fields) => {
                let sorted: BTreeMap<_, _> = fields.iter().collect();
                out.push('{');
                for (i, (key, value)) in sorted.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    ascii(&Value::from(key.as_str()).to_string(), out);
                    out.push(':');
                    write(value, out);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            other => ascii(&other.to_string(), out),
        }
    }
    fn ascii(json: &str, out: &mut String) {
        for c in json.chars() {
            if c.is_ascii() {
                out.push(c);
            } else {
                let mut units = [0; 2];
                for unit in c.encode_utf16(&mut units) {
                    // Writing to a string cannot fail.
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

macro_rules! signed_grant {
    ($name:ident, $prefix:literal, $label:literal) => {
        impl SignedGrant for $name {
            const PREFIX: &'static str = $prefix;
            const LABEL: &'static str = $label;

            fn envelope(&self) -> &Envelope {
                &self.envelope
            }

            fn envelope_mut(&mut self) -> &mut Envelope {
                &mut self.envelope
            }
        }
    };
}

/// What a run's agent may call on `/mcp/datasources`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DatasourceGrant {
    #[serde(flatten)]
    pub envelope: Envelope,
    /// Source id to operation names. An empty list grants nothing. Required
    /// in a token.
    pub grants: BTreeMap<String, Vec<String>>,
}

impl DatasourceGrant {
    pub fn allows(&self, source: &str, operation: &str) -> bool {
        self.grants.get(source).is_some_and(|ops| ops.iter().any(|o| o == operation))
    }

    pub fn is_empty(&self) -> bool {
        self.grants.values().all(Vec::is_empty)
    }
}

signed_grant!(DatasourceGrant, "dsg1", "data source grant");

/// Level of a [`BrainGrant`]. There is no `none`: an agent without access gets
/// no grant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantedBrain {
    #[default]
    Read,
    Write,
}

/// What a run's agent may do on the shared memory at `/mcp/brain`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrainGrant {
    #[serde(flatten)]
    pub envelope: Envelope,
    #[serde(default)]
    pub workflow_id: String,
    /// The workflow's team, whose brain is used if it has one.
    #[serde(default)]
    pub team_id: String,
    /// Required in a token.
    pub access: GrantedBrain,
    /// Slug prefixes (`a/b/`) writable besides the default namespace.
    #[serde(default)]
    pub write_prefixes: Vec<String>,
}

signed_grant!(BrainGrant, "brg1", "brain grant");

/// One report an HTTP agent makes on `/runs/{id}/agent/*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallbackKind {
    Output,
    Question,
    Input,
    Progress,
}

/// What one agent step may report about its run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallbackGrant {
    #[serde(flatten)]
    pub envelope: Envelope,
    #[serde(default)]
    pub step_id: String,
    /// The attempt the grant was made for.
    #[serde(default)]
    pub scope: String,
    /// Required in a token.
    pub kinds: Vec<CallbackKind>,
}

impl Default for CallbackGrant {
    fn default() -> Self {
        use CallbackKind::{Input, Output, Progress, Question};
        Self {
            envelope: Envelope::default(),
            step_id: String::new(),
            scope: String::new(),
            kinds: vec![Output, Question, Input, Progress],
        }
    }
}

impl CallbackGrant {
    pub fn allows(&self, run_id: &str, kind: CallbackKind) -> bool {
        self.envelope.run_id == run_id && self.kinds.contains(&kind)
    }
}

signed_grant!(CallbackGrant, "cbg1", "callback grant");

#[cfg(test)]
#[path = "signed_tests.rs"]
mod tests;
