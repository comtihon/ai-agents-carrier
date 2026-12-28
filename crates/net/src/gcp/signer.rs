//! Signatures of carrier's own Google identity: with the private key of a
//! service account file, or by asking IAM where no key exists (Workload
//! Identity, Cloud Run).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{json, Error, Result, Value};
use reqwest::{Method, StatusCode};
use tokio::sync::OnceCell;

use super::adc::Credentials;
use super::{AccessTokens, AdcConfig, CLOUD_PLATFORM, IAM};
use crate::client::HttpClient;
use crate::jws::RsaSigner;

const TIMEOUT: Duration = Duration::from_secs(15);

/// Signs as one service account.
#[async_trait]
pub trait ServiceAccountSigner: Send + Sync {
    async fn email(&self) -> Result<String>;
    /// RSA PKCS#1 v1.5 with SHA-256.
    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>>;
}

/// The signer that Application Default Credentials amount to. `None` for a
/// person's credentials (`gcloud auth application-default login`), which cannot
/// sign. `http` must be a [`HttpClient::trusted`] one, `tokens` those of the
/// same `adc`. Without a key nothing is contacted until something is signed.
pub async fn service_account_signer(
    http: HttpClient,
    tokens: Arc<dyn AccessTokens>,
    adc: &AdcConfig,
) -> Result<Option<Arc<dyn ServiceAccountSigner>>> {
    let (credentials, file) = adc.credentials().await?;
    match credentials {
        Credentials::Metadata => Ok(Some(Arc::new(IamSigner::new(http, tokens, &adc.metadata_url)))),
        Credentials::AuthorizedUser { .. } => Ok(None),
        Credentials::ServiceAccount { client_email, private_key, .. } => {
            let key = RsaSigner::from_pem(&private_key).map_err(|e| {
                let file = file.map(|f| f.display().to_string()).unwrap_or_default();
                Error::Unavailable(format!("Google credentials {file}: {e}"))
            })?;
            Ok(Some(Arc::new(KeySigner { email: client_email, key })))
        }
    }
}

/// Signs with a private key held by this process.
struct KeySigner {
    email: String,
    key: RsaSigner,
}

#[async_trait]
impl ServiceAccountSigner for KeySigner {
    async fn email(&self) -> Result<String> {
        Ok(self.email.clone())
    }

    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        self.key.sign_bytes(message)
    }
}

/// Signs through the IAM Credentials API as the account of the metadata server.
struct IamSigner {
    http: HttpClient,
    tokens: Arc<dyn AccessTokens>,
    metadata_url: String,
    iam_url: String,
    email: OnceCell<String>,
}

impl fmt::Debug for IamSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IamSigner").field("email", &self.email.get()).finish_non_exhaustive()
    }
}

impl IamSigner {
    fn new(http: HttpClient, tokens: Arc<dyn AccessTokens>, metadata_url: &str) -> Self {
        let metadata_url = metadata_url.trim_end_matches('/').to_owned();
        Self { http, tokens, metadata_url, iam_url: IAM.into(), email: OnceCell::new() }
    }

    async fn ask_email(&self) -> Result<String> {
        let failed = |why: String| Error::Unavailable(format!("cannot tell carrier's Google service account: {why}"));
        let url = format!("{}/computeMetadata/v1/instance/service-accounts/default/email", self.metadata_url);
        let request = self.http.request(Method::GET, &url).header("Metadata-Flavor", "Google").timeout(TIMEOUT);
        let response = self.http.send(request).await.map_err(|e| failed(e.to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!("the metadata server answered HTTP {}", response.status().as_u16())));
        }
        let email = response.text().await.map_err(|e| failed(e.without_url().to_string()))?;
        Some(email.trim().to_owned()).filter(|e| !e.is_empty()).ok_or_else(|| failed("it has none".into()))
    }
}

#[async_trait]
impl ServiceAccountSigner for IamSigner {
    async fn email(&self) -> Result<String> {
        self.email.get_or_try_init(|| self.ask_email()).await.cloned()
    }

    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        let email = self.email().await?;
        let token = self.tokens.token(&[CLOUD_PLATFORM]).await?;
        let url = format!("{}/projects/-/serviceAccounts/{email}:signBlob", self.iam_url);
        let body = json!({"payload": STANDARD.encode(message)});
        let request = self.http.request(Method::POST, &url).bearer_auth(token).json(&body).timeout(TIMEOUT);
        let response = self.http.send(request).await?;
        let status = response.status();
        if !status.is_success() {
            let message = format!(
                "carrier cannot sign as '{email}': HTTP {}. Its service account needs \
                 roles/iam.serviceAccountTokenCreator on itself.",
                status.as_u16()
            );
            let retry = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
            return Err(if retry { Error::Unavailable(message) } else { Error::Upstream(message) });
        }
        let answer: Value = response.json().await.unwrap_or_default();
        let signature = answer["signedBlob"].as_str().and_then(|text| STANDARD.decode(text).ok());
        signature.ok_or_else(|| Error::Upstream(format!("cannot sign as '{email}': malformed response")))
    }
}

#[cfg(test)]
mod tests;
