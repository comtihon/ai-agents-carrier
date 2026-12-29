//! What the integrations protect and resolve their secrets with.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_config::Secrets;
use carrier_core::ports::SecretSource;
use carrier_core::{Error, Result};
use carrier_integrations::shared::secrets::{KeyService, Vault};

use crate::app::Base;

/// Secrets named by a Secret Manager reference, never by a configuration name.
struct References(Arc<Secrets>);

#[async_trait]
impl SecretSource for References {
    async fn get(&self, reference: &str) -> Result<Option<String>> {
        Ok(Some(self.0.read_reference(reference).await?).filter(|value| !value.is_empty()))
    }
}

/// Configuration values that may leave carrier: credentials that are not its
/// own.
struct Forwardable(Arc<Secrets>);

#[async_trait]
impl SecretSource for Forwardable {
    async fn get(&self, name: &str) -> Result<Option<String>> {
        if !self.0.is_forwardable(name) {
            return Ok(None);
        }
        self.0.get(name).await
    }
}

/// Stands in for Cloud KMS where carrier has no Google identity.
struct NoKeys;

fn no_kms<T>() -> Result<T> {
    Err(Error::Unavailable(
        "secrets cannot be encrypted here: this carrier has no Google credentials for Cloud KMS".into(),
    ))
}

#[async_trait]
impl KeyService for NoKeys {
    async fn encrypt(&self, _: &str, _: &[u8], _: &[u8]) -> Result<Vec<u8>> {
        no_kms()
    }

    async fn decrypt(&self, _: &str, _: &[u8], _: &[u8]) -> Result<Vec<u8>> {
        no_kms()
    }
}

/// The vault of an integration; `own_key` is the KMS key only it uses.
pub(super) fn vault(base: &Base, own_key: Option<&str>) -> Vault {
    let keys: Arc<dyn KeyService> = match &base.google {
        Some(google) => Arc::new(google.client.clone()),
        None => Arc::new(NoKeys),
    };
    Vault {
        keys,
        refs: Arc::new(References(Arc::clone(&base.secrets))),
        kms_key: base.settings.integration_kms_key(own_key).map(str::to_owned),
        // Checked when the settings were read.
        local_key: base.settings.integration_local_key().ok().flatten(),
        bindings: Arc::new(base.settings.datasources.secret_host_bindings.clone()),
    }
}

pub(super) fn forwardable(base: &Base) -> Arc<dyn SecretSource> {
    Arc::new(Forwardable(Arc::clone(&base.secrets)))
}
