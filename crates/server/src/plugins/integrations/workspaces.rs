use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{ScriptWorkspace, WorkspaceArchives};
use carrier_core::Result;
use carrier_net::HttpClient;
use carrier_store::blob::{GcsUrlSigner, GcsWorkspaces};
use tokio::sync::OnceCell;

use crate::app::Google;

/// Workspace archives, signed as whatever account carrier has. Which one that
/// is may take a request to the metadata server, so it is found out when the
/// first URL is wanted, and again if that failed.
pub(super) struct Workspaces {
    http: HttpClient,
    google: Google,
    ttl: Duration,
    signing: OnceCell<GcsWorkspaces>,
}

impl Workspaces {
    pub(super) fn new(http: HttpClient, google: Google, ttl: Duration) -> Self {
        Self { http, google, ttl, signing: OnceCell::new() }
    }

    async fn discover(&self) -> Result<GcsWorkspaces> {
        let signer = GcsUrlSigner::discover(self.http.clone(), self.google.tokens.clone(), &self.google.adc).await?;
        Ok(GcsWorkspaces::new(signer, self.ttl))
    }
}

#[async_trait]
impl WorkspaceArchives for Workspaces {
    async fn sign(&self, bucket: &str, path: &str, exclude: &[String]) -> Result<ScriptWorkspace> {
        self.signing.get_or_try_init(|| self.discover()).await?.sign(bucket, path, exclude).await
    }
}
