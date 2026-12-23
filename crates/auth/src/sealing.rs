//! Keeping secrets encrypted in the database with a Cloud KMS key.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{Error, Result};
use carrier_net::gcp::GcpClient;

/// Marks a sealed value and its format.
const PREFIX: &str = "kms1:";

/// Encrypts and decrypts single values. Each is bound to a context (what it
/// belongs to), so that a sealed value copied elsewhere does not open.
#[derive(Clone)]
pub struct Sealer {
    client: GcpClient,
    key: String,
}

impl Sealer {
    /// `key`: `projects/…/cryptoKeys/…`.
    pub fn new(client: GcpClient, key: impl Into<String>) -> Self {
        Self { client, key: key.into() }
    }

    /// Whether `text` is a sealed value.
    pub fn is_sealed(text: &str) -> bool {
        text.starts_with(PREFIX)
    }

    pub async fn seal(&self, value: &str, context: &str) -> Result<String> {
        let sealed = self.client.encrypt(&self.key, value.as_bytes(), context.as_bytes()).await?;
        Ok(format!("{PREFIX}{}", STANDARD.encode(sealed)))
    }

    /// Errors never contain the value.
    pub async fn open(&self, sealed: &str, context: &str) -> Result<String> {
        let unreadable = || Error::Internal(format!("the sealed value of {context} is damaged; set it again"));
        let sealed = sealed.strip_prefix(PREFIX).and_then(|s| STANDARD.decode(s).ok()).ok_or_else(unreadable)?;
        let value = self.client.decrypt(&self.key, &sealed, context.as_bytes()).await?;
        String::from_utf8(value).map_err(|_| unreadable())
    }
}
