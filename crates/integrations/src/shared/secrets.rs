//! Secrets typed into the UI: stored encrypted (with Cloud KMS, else with a key
//! of the deployment) or as a reference to a secret store, never as plain text.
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
use carrier_net::local_key::LocalKey;
use carrier_net::mask::masker;
use serde::{Deserialize, Serialize};

/// What encrypted a stored secret, which its first characters say. A secret
/// stays readable after the deployment changed to the other one, as long as it
/// has both keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Kms,
    Local,
}

impl Scheme {
    fn prefix(self) -> &'static str {
        match self {
            Self::Kms => "kms1:",
            Self::Local => "local1:",
        }
    }

    /// How `stored` is encrypted, and the ciphertext.
    fn of(stored: &str) -> Option<(Self, &str)> {
        [Self::Kms, Self::Local].into_iter().find_map(|scheme| Some((scheme, stored.strip_prefix(scheme.prefix())?)))
    }
}

/// Encrypts with the key called `key`.
#[async_trait]
pub trait KeyService: Send + Sync {
    /// `aad` must be given again to decrypt.
    async fn encrypt(&self, key: &str, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>>;
    /// The inverse of [`Self::encrypt`].
    async fn decrypt(&self, key: &str, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>>;
}

#[async_trait]
impl KeyService for LocalKey {
    async fn encrypt(&self, _: &str, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        Self::encrypt(self, plaintext, aad)
    }

    async fn decrypt(&self, _: &str, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        Self::decrypt(self, ciphertext, aad)
    }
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
    /// Encrypts typed-in secrets with `kms_key`.
    pub keys: Arc<dyn KeyService>,
    /// Resolves references.
    pub refs: Arc<dyn SecretSource>,
    /// `INTEGRATION_SECRET_KMS_KEY`, else `DATASOURCE_SECRET_KMS_KEY`.
    pub kms_key: Option<String>,
    /// `INTEGRATION_SECRET_LOCAL_KEY`: encrypts them where there is no
    /// `kms_key`.
    pub local_key: Option<LocalKey>,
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
        self.scheme().is_some()
    }

    /// What encrypts new secrets.
    fn scheme(&self) -> Option<Scheme> {
        [Scheme::Kms, Scheme::Local].into_iter().find(|scheme| self.keys(*scheme).is_some())
    }

    /// `None` when the deployment has no such key.
    fn keys(&self, scheme: Scheme) -> Option<(&dyn KeyService, &str)> {
        match scheme {
            Scheme::Kms => {
                let key = self.vault.kms_key.as_deref().map(str::trim).filter(|k| !k.is_empty())?;
                Some((&*self.vault.keys, key))
            }
            Scheme::Local => self.vault.local_key.as_ref().map(|key| (key as &dyn KeyService, "")),
        }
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
        let with = self.scheme().and_then(|scheme| Some((scheme, self.keys(scheme)?)));
        let (scheme, (keys, key)) = with.ok_or_else(|| {
            Error::Invalid(format!(
                "{label}: no key to encrypt it with is configured (INTEGRATION_SECRET_KMS_KEY / \
                 DATASOURCE_SECRET_KMS_KEY / INTEGRATION_SECRET_LOCAL_KEY), so a typed secret cannot be stored \
                 safely. Use a Secret Manager reference or the settings of the deployment."
            ))
        })?;
        let sealed = keys.encrypt(key, value.as_bytes(), &self.aad(field, url)).await.map_err(|error| {
            tracing::warn!(integration = self.name, field, %error, "encrypting a secret failed");
            Error::Upstream(format!("{label}: encryption failed"))
        })?;
        let secret_enc = format!("{}{}", scheme.prefix(), STANDARD.encode(sealed));
        Ok(Some(StoredSecret { secret_enc, ..StoredSecret::default() }))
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
                let (scheme, sealed) =
                    Scheme::of(&stored.secret_enc).ok_or_else(|| failed("unknown encrypted secret format"))?;
                let (keys, key) = self.keys(scheme).ok_or_else(|| match scheme {
                    Scheme::Kms => failed("no KMS key configured to decrypt it"),
                    Scheme::Local => failed("INTEGRATION_SECRET_LOCAL_KEY is not set, which it is encrypted with"),
                })?;
                let sealed = STANDARD.decode(sealed).map_err(|_| failed("malformed ciphertext"))?;
                let plain = keys.decrypt(key, &sealed, &self.aad(field, url)).await.map_err(|error| {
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
        let (_, sealed) = Scheme::of(&sealed.secret_enc).ok_or_else(|| Error::internal("nothing was sealed"))?;
        let raw = STANDARD.decode(sealed).map_err(Error::internal)?;
        Ok(carrier_net::jws::encode(raw))
    }

    /// The inverse of [`Self::seal`]; `None` when it was not sealed here.
    pub async fn open(&self, field: &str, sealed: &str, url: &str) -> Option<String> {
        let raw = carrier_net::jws::decode(sealed)?;
        let (keys, key) = self.keys(self.scheme()?)?;
        let plain = keys.decrypt(key, &raw, &self.aad(field, url)).await.ok()?;
        String::from_utf8(plain).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::vault;

    const URL: &str = "https://api.example.com";

    fn codec(kms: bool, local: bool) -> SecretCodec {
        let kms_key = kms.then(|| "key".to_owned());
        let local_key = local.then(|| LocalKey::parse(&STANDARD.encode([1; 32])).unwrap());
        SecretCodec::new("github", Vault { kms_key, local_key, ..vault(&[]) })
    }

    async fn stored(codec: &SecretCodec) -> StoredSecret {
        codec.protect("private_key", &SecretInput::typed("sk-unit-test"), URL).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn kms_is_preferred_and_both_stay_readable() {
        let (local, both) = (stored(&codec(false, true)).await, stored(&codec(true, true)).await);
        assert!(local.secret_enc.starts_with("local1:") && both.secret_enc.starts_with("kms1:"));
        for secret in [&local, &both] {
            assert_eq!(codec(true, true).reveal("private_key", secret, URL).await.unwrap(), "sk-unit-test");
        }
        let error = codec(true, false).reveal("private_key", &local, URL).await.unwrap_err().to_string();
        assert!(error.contains("INTEGRATION_SECRET_LOCAL_KEY is not set"), "{error}");
        let codec = codec(false, true);
        // It belongs to its field and host.
        assert!(codec.reveal("webhook_secret", &local, URL).await.is_err());
        assert!(codec.reveal("private_key", &local, "https://other.example.com").await.is_err());
    }

    #[tokio::test]
    async fn without_any_key_nothing_is_stored() {
        let codec = codec(false, false);
        assert!(!codec.can_encrypt());
        let refused = codec.protect("private_key", &SecretInput::typed("sk-unit-test"), URL).await.unwrap_err();
        assert!(refused.to_string().contains("INTEGRATION_SECRET_LOCAL_KEY"), "{refused}");
    }

    #[tokio::test]
    async fn sealed_text_opens_with_the_local_key_too() {
        let codec = codec(false, true);
        let sealed = codec.seal("state", "claims", URL).await.unwrap();
        assert_eq!(codec.open("state", &sealed, URL).await.as_deref(), Some("claims"));
        assert_eq!(codec.open("other", &sealed, URL).await, None);
    }
}
