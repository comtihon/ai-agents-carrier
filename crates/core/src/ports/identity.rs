use async_trait::async_trait;

use super::ScriptWorkspace;
use crate::Result;

/// Tokens of the deployment's own OAuth2 identities.
#[async_trait]
pub trait ServiceIdentity: Send + Sync {
    /// An access token of `identity` (`None` = the default one) for a request
    /// to `url`. [`crate::Error::Forbidden`] when the token may not be sent to
    /// that host, so a caller cannot forget the check.
    async fn token(&self, identity: Option<&str>, url: &str) -> Result<String>;
}

/// Signs access to the workspace archive of a run
/// (`gs://<bucket>/<path>/workspace.tar.gz`), the object agents with an `s3`
/// add-on restore and upload.
#[async_trait]
pub trait WorkspaceArchives: Send + Sync {
    /// [`crate::Error::Unavailable`] when carrier cannot sign URLs.
    async fn sign(&self, bucket: &str, path: &str, exclude: &[String]) -> Result<ScriptWorkspace>;
}
