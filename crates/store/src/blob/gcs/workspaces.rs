//! Workspace archives of runs: one object that agents in pods, agents on
//! runners and sandboxed scripts restore from and upload to.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::{ScriptWorkspace, SignedMethod, WorkspaceArchives};
use carrier_core::{Error, Result};

use super::signing::{GcsUrlSigner, SignRequest, MAX_TTL};

/// The object the agent image restores and uploads by itself, too.
const ARCHIVE: &str = "workspace.tar.gz";
const ARCHIVE_TYPE: &str = "application/gzip";

/// Signs `gs://<bucket>/<path>/workspace.tar.gz` in whatever bucket the
/// workflow or agent names; IAM decides which of them carrier may use.
pub struct GcsWorkspaces {
    signer: Option<GcsUrlSigner>,
    ttl: Duration,
}

impl GcsWorkspaces {
    /// `signer`: what [`GcsUrlSigner::discover`] returned; without one every
    /// request fails. `ttl` (`ACP_RUNNER_WORKSPACE_URL_TTL_S`) is how long the
    /// URLs stay valid, between one second and the seven days Google allows.
    pub fn new(signer: Option<GcsUrlSigner>, ttl: Duration) -> Self {
        Self { signer, ttl: ttl.clamp(Duration::from_secs(1), MAX_TTL) }
    }
}

#[async_trait]
impl WorkspaceArchives for GcsWorkspaces {
    async fn sign(&self, bucket: &str, path: &str, exclude: &[String]) -> Result<ScriptWorkspace> {
        let path = path.trim_matches('/');
        if bucket.is_empty() || path.is_empty() {
            return Err(Error::Invalid("a workspace needs a bucket and a path".into()));
        }
        // An HTTP client would resolve these and ask for another object.
        if path.split('/').any(|segment| matches!(segment, "." | "..")) {
            return Err(Error::Invalid(format!("workspace path '{path}' must not contain '.' or '..'")));
        }
        let object = format!("{path}/{ARCHIVE}");
        let uri = format!("gs://{bucket}/{object}");
        let cannot = |why: &str| {
            Error::Unavailable(format!(
                "carrier cannot sign URLs for {uri} ({why}); under Workload Identity its service account needs \
                 roles/iam.serviceAccountTokenCreator on itself"
            ))
        };
        let signer = self.signer.as_ref().ok_or_else(|| cannot("its credentials are not a service account's"))?;
        let request = |method, content_type| SignRequest {
            bucket,
            object: &object,
            method,
            ttl: self.ttl,
            content_type,
            filename: None,
        };
        let (download, upload) = (request(SignedMethod::Get, None), request(SignedMethod::Put, Some(ARCHIVE_TYPE)));
        let (download_url, upload_url) =
            tokio::try_join!(signer.sign(&download), signer.sign(&upload)).map_err(|e| cannot(&e.to_string()))?;
        Ok(ScriptWorkspace {
            download_url,
            upload_url,
            upload_headers: BTreeMap::from([("content-type".to_owned(), ARCHIVE_TYPE.to_owned())]),
            exclude: exclude.iter().filter(|e| !e.is_empty()).cloned().collect(),
            uri,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use carrier_net::gcp::ServiceAccountSigner;

    use super::*;

    struct Account(bool);

    #[async_trait]
    impl ServiceAccountSigner for Account {
        async fn email(&self) -> Result<String> {
            Ok("sa@p.iam.gserviceaccount.com".into())
        }
        async fn sign(&self, _: &[u8]) -> Result<Vec<u8>> {
            self.0.then(|| vec![1, 0xab]).ok_or_else(|| Error::Forbidden("signBlob denied".into()))
        }
    }

    fn archives(may_sign: bool, ttl: Duration) -> GcsWorkspaces {
        GcsWorkspaces::new(Some(GcsUrlSigner::new(Arc::new(Account(may_sign)))), ttl)
    }

    #[tokio::test]
    async fn both_urls_name_the_archive_of_the_path() {
        let exclude = ["*.tmp".to_owned(), String::new()];
        let signed = archives(true, Duration::from_secs(600)).sign("b", "/runs/r 1/", &exclude).await.unwrap();
        for url in [&signed.download_url, &signed.upload_url] {
            assert!(url.starts_with("https://storage.googleapis.com/b/runs/r%201/workspace.tar.gz?"), "{url}");
            assert!(url.contains("X-Goog-Expires=600&") && url.ends_with("X-Goog-Signature=01ab"), "{url}");
        }
        assert!(signed.download_url.contains("X-Goog-SignedHeaders=host&"));
        assert!(signed.upload_url.contains("X-Goog-SignedHeaders=content-type%3Bhost&"));
        assert_eq!(signed.uri, "gs://b/runs/r 1/workspace.tar.gz");
        let shown = signed.to_value();
        assert_eq!(shown["upload_headers"], carrier_core::json!({"content-type": "application/gzip"}));
        assert_eq!(shown["exclude"], carrier_core::json!(["*.tmp"]));
        assert!(shown.get("uri").is_none());
    }

    #[tokio::test]
    async fn the_lifetime_stays_within_what_google_accepts() {
        for (days, seconds) in [(0, 1), (1, 86_400), (30, 604_800)] {
            let signed = archives(true, Duration::from_secs(days * 86_400)).sign("b", "p", &[]).await.unwrap();
            assert!(signed.upload_url.contains(&format!("X-Goog-Expires={seconds}&")), "{days} days");
        }
    }

    #[tokio::test]
    async fn refusals_say_what_to_do() {
        let day = Duration::from_secs(86_400);
        for archives in [GcsWorkspaces::new(None, day), archives(false, day)] {
            let error = archives.sign("b", "p", &[]).await.unwrap_err();
            assert!(
                matches!(&error, Error::Unavailable(m) if m.contains("gs://b/p/workspace.tar.gz")
                && m.contains("roles/iam.serviceAccountTokenCreator")),
                "{error}"
            );
        }
        for (bucket, path) in [("", "p"), ("b", "/"), ("b", "runs/../other"), ("b", "./x")] {
            let refused = archives(true, day).sign(bucket, path, &[]).await;
            assert!(matches!(refused, Err(Error::Invalid(_))), "{bucket}/{path}");
        }
    }
}
