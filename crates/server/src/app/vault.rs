use std::sync::Arc;

use async_trait::async_trait;
use carrier_auth::sealing::Sealer;
use carrier_config::Secrets;
use carrier_core::ports::SecretSource;
use carrier_core::{Error, Result};
use carrier_datasources::SecretVault;

/// The secrets a data source may use: configuration keys that look like
/// credentials and are not carrier's own, Secret Manager references, and
/// values sealed with the deployment's KMS key.
pub struct Vault {
    secrets: Arc<Secrets>,
    sealer: Option<Sealer>,
}

impl Vault {
    /// `sealer`: `None` without `DATASOURCE_SECRET_KMS_KEY`.
    pub fn new(secrets: Arc<Secrets>, sealer: Option<Sealer>) -> Self {
        Self { secrets, sealer }
    }

    fn sealer(&self) -> Result<&Sealer> {
        self.sealer.as_ref().ok_or_else(|| {
            Error::Unavailable("secrets cannot be sealed on this carrier: set DATASOURCE_SECRET_KMS_KEY".into())
        })
    }
}

#[async_trait]
impl SecretVault for Vault {
    async fn config(&self, key: &str) -> Result<Option<String>> {
        if !self.secrets.is_forwardable(key) {
            return Ok(None);
        }
        self.secrets.get(key).await
    }

    async fn reference(&self, reference: &str) -> Result<Option<String>> {
        Ok(Some(self.secrets.read_reference(reference).await?).filter(|value| !value.is_empty()))
    }

    async fn seal(&self, value: &str, context: &str) -> Result<String> {
        self.sealer()?.seal(value, context).await
    }

    async fn open(&self, sealed: &str, context: &str) -> Result<String> {
        self.sealer()?.open(sealed, context).await
    }
}
