//! Secrets typed into the UI: stored as KMS ciphertext or as a reference to a
//! secret store, never as plain text.
//!
//! The additional authenticated data of a ciphertext names the integration, the
//! field and the host the secret is sent to, so editing the database cannot
//! move it to another field or have it sent elsewhere. A reference must be bound
//! to that host by the operator (`SECRET_HOST_BINDINGS`).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::ports::SecretSource;
use carrier_core::{Error, Result};
use carrier_net::binding::url_host;
use carrier_net::egress::host_matches;
use carrier_net::gcp::GcpClient;
use carrier_net::mask::masker;
use serde::{Deserialize, Serialize};

/// Marks the format of a stored ciphertext.
const PREFIX: &str = "kms1:";

/// Encrypts with a key carrier never sees (Cloud KMS).
#[async_trait]
pub trait KeyService: Send + Sync {
    /// `aad` must be given again to decrypt.
    async fn encrypt(&self, key: &str, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>>;
    /// The inverse of [`Self::encrypt`].
    async fn decrypt(&self, key: &str, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>>;
}

#[async_trait]
impl KeyService for GcpClient {
    async fn encrypt(&self, key: &str, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        Self::encrypt(self, key, plaintext, aad).await
    }

    async fn decrypt(&self, key: &str, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        Self::decrypt(self, key, ciphertext, aad).await
    }
}

/// How a stored secret is held.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredSecret {
    /// Ciphertext.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub secret_enc: String,
    /// Name in the secret store.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub secret_ref: String,
}

impl StoredSecret {
    /// The form shown to people; `None` when unset.
    pub fn kind(&self) -> Option<SecretKind> {
        if !self.secret_ref.is_empty() {
            Some(SecretKind::SecretRef)
        } else if !self.secret_enc.is_empty() {
            Some(SecretKind::Encrypted)
        } else {
            None
        }
    }
}

/// Where a secret comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    /// Set by the deployment.
    Deployment,
    /// Typed into the UI.
    Encrypted,
    /// A reference to the secret store.
    SecretRef,
}

/// A secret as the settings endpoints take it: a value, a reference, or
/// neither, which clears it.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct SecretInput {
    /// The secret itself.
    pub value: Option<String>,
    /// Its name in the secret store.
    pub secret_ref: Option<String>,
}

impl SecretInput {
    /// A typed-in secret.
    pub fn typed(value: impl Into<String>) -> Self {
        Self { value: Some(value.into()), secret_ref: None }
    }

    /// The typed-in value, trimmed; empty when there is none.
    pub fn text(&self) -> &str {
        self.value.as_deref().unwrap_or_default().trim()
    }
}

impl fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretInput").field("secret_ref", &self.secret_ref).finish_non_exhaustive()
    }
}

/// The deployment's means of protecting secrets, shared by all integrations.
#[derive(Clone)]
pub struct Vault {
    /// Encrypts typed-in secrets.
    pub keys: Arc<dyn KeyService>,
    /// Resolves references.
    pub refs: Arc<dyn SecretSource>,
    /// `INTEGRATION_SECRET_KMS_KEY`, else `DATASOURCE_SECRET_KMS_KEY`.
    pub kms_key: Option<String>,
    /// `SECRET_HOST_BINDINGS`: reference → hosts it may be sent to.
    pub bindings: Arc<BTreeMap<String, Vec<String>>>,
}

impl Vault {
    /// The same vault with an integration's own key, if it has one.
    pub fn with_key(mut self, specific: Option<String>) -> Self {
        self.kms_key = specific.filter(|k| !k.trim().is_empty()).or(self.kms_key);
        self
    }
}

/// Protects and reveals the secrets of one integration.
#[derive(Clone)]
pub struct SecretCodec {
    name: String,
    vault: Vault,
}

fn label(field: &str) -> String {
    field.replace('_', " ")
}

impl SecretCodec {
    /// `name` becomes part of the authenticated data.
    pub fn new(name: impl Into<String>, vault: Vault) -> Self {
        Self { name: name.into(), vault }
    }

    /// Whether a typed-in secret can be stored.
    pub fn can_encrypt(&self) -> bool {
        self.key().is_some()
    }

    fn key(&self) -> Option<&str> {
        self.vault.kms_key.as_deref().map(str::trim).filter(|k| !k.is_empty())
    }

    fn aad(&self, field: &str, url: &str) -> Vec<u8> {
        format!("carrier-integration:{}:{field}:{}", self.name, url_host(url)).into_bytes()
    }

    /// Refuse a reference that may not be sent to the host of `url`.
    pub fn check_binding(&self, reference: &str, url: &str) -> Result<()> {
        let hosts = self.vault.bindings.get(reference).map(Vec::as_slice).unwrap_or_default();
        if hosts.is_empty() {
            return Err(Error::Invalid(format!(
                "'{reference}' is not bound to any host; an operator must add it to SECRET_HOST_BINDINGS before a \
                 data source can use it"
            )));
        }
        let host = url_host(url);
        if host.is_empty() || !host_matches(&host, hosts) {
            let target = if host.is_empty() { "an unknown host" } else { &host };
            return Err(Error::Invalid(format!(
                "'{reference}' may only be sent to {}, not to {target}",
                hosts.join(", ")
            )));
        }
        Ok(())
    }

    /// The form to store; `None` when `input` clears the secret. `url` is where
    /// the secret will be sent.
    pub async fn protect(&self, field: &str, input: &SecretInput, url: &str) -> Result<Option<StoredSecret>> {
        let reference = input.secret_ref.as_deref().unwrap_or_default().trim();
        let (value, label) = (input.text(), label(field));
        if !reference.is_empty() {
            if !value.is_empty() {
                return Err(Error::Invalid(format!("{label}: give a value or a secret_ref, not both")));
            }
            self.check_binding(reference, url)?;
            return Ok(Some(StoredSecret { secret_ref: reference.to_owned(), ..StoredSecret::default() }));
        }
        if value.is_empty() {
            return Ok(None);
        }
        let key = self.key().ok_or_else(|| {
            Error::Invalid(format!(
                "{label}: no KMS key is configured (INTEGRATION_SECRET_KMS_KEY / DATASOURCE_SECRET_KMS_KEY), so a \
                 typed secret cannot be stored safely. Use a Secret Manager reference or the Helm values."
            ))
        })?;
        let sealed = self.vault.keys.encrypt(key, value.as_bytes(), &self.aad(field, url)).await.map_err(|error| {
            tracing::warn!(integration = self.name, field, %error, "encrypting a secret failed");
            Error::Upstream(format!("{label}: KMS encryption failed"))
        })?;
        Ok(Some(StoredSecret { secret_enc: format!("{PREFIX}{}", STANDARD.encode(sealed)), ..StoredSecret::default() }))
    }

    /// The plain text of a stored secret; empty when unset. It is made known to
    /// the masker.
    pub async fn reveal(&self, field: &str, stored: &StoredSecret, url: &str) -> Result<String> {
        let failed = |why: &str| Error::Unavailable(format!("{} {}: {why}", self.name, label(field)));
        let value = match stored.kind() {
            None => return Ok(String::new()),
            Some(SecretKind::SecretRef) => {
                let value = self.vault.refs.get(&stored.secret_ref).await.ok().flatten();
                let value = value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
                value.ok_or_else(|| failed("the Secret Manager reference could not be read"))?
            }
            Some(_) => {
                let sealed = stored.secret_enc.strip_prefix(PREFIX);
                let sealed = sealed.ok_or_else(|| failed("unknown encrypted secret format"))?;
                let key = self.key().ok_or_else(|| failed("no KMS key configured to decrypt it"))?;
                let sealed = STANDARD.decode(sealed).map_err(|_| failed("malformed ciphertext"))?;
                let plain = self.vault.keys.decrypt(key, &sealed, &self.aad(field, url)).await.map_err(|error| {
                    tracing::warn!(integration = self.name, field, %error, "decrypting a secret failed");
                    failed("decryption failed")
                })?;
                String::from_utf8(plain).map_err(|_| failed("decryption failed"))?
            }
        };
        masker().add(&value);
        Ok(value)
    }

    /// Seal short text so that only this carrier can read it back; URL-safe.
    pub async fn seal(&self, field: &str, text: &str, url: &str) -> Result<String> {
        let sealed = self.protect(field, &SecretInput::typed(text), url).await?.unwrap_or_default();
        let raw = STANDARD.decode(sealed.secret_enc.trim_start_matches(PREFIX)).map_err(Error::internal)?;
        Ok(carrier_net::jws::encode(raw))
    }

    /// The inverse of [`Self::seal`]; `None` when it was not sealed here.
    pub async fn open(&self, field: &str, sealed: &str, url: &str) -> Option<String> {
        let raw = carrier_net::jws::decode(sealed)?;
        let plain = self.vault.keys.decrypt(self.key()?, &raw, &self.aad(field, url)).await.ok()?;
        String::from_utf8(plain).ok()
    }
}
