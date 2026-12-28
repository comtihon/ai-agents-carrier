//! Google Cloud with carrier's own identity: access tokens, Secret Manager and
//! KMS over REST. No key is stored on Workload Identity or Cloud Run.
//!
//! Nothing here logs or quotes a payload; errors name resources only.

mod adc;
mod signer;

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::{json, Error, Result, Value};
use reqwest::Method;

pub use adc::{AdcConfig, AdcTokens, Impersonated};
pub use signer::{service_account_signer, ServiceAccountSigner};

use crate::client::HttpClient;

const IAM: &str = "https://iamcredentials.googleapis.com/v1";

pub const CLOUD_PLATFORM: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Issues Google access tokens for one identity.
#[async_trait]
pub trait AccessTokens: Send + Sync {
    /// A token valid for at least a few minutes.
    async fn token(&self, scopes: &[&str]) -> Result<String>;
}

/// The four Secret Manager and KMS calls carrier makes.
#[derive(Clone)]
pub struct GcpClient {
    http: HttpClient,
    tokens: Arc<dyn AccessTokens>,
    secret_manager: String,
    kms: String,
}

impl fmt::Debug for GcpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GcpClient")
    }
}

fn decode(what: &str, value: &Value) -> Result<Vec<u8>> {
    let text = value.as_str().unwrap_or_default();
    STANDARD.decode(text).map_err(|_| Error::Upstream(format!("{what}: malformed response")))
}

impl GcpClient {
    pub fn new(http: HttpClient, tokens: Arc<dyn AccessTokens>) -> Self {
        Self {
            http,
            tokens,
            secret_manager: "https://secretmanager.googleapis.com/v1".into(),
            kms: "https://cloudkms.googleapis.com/v1".into(),
        }
    }

    /// Talk to other endpoints (an emulator).
    pub fn with_endpoints(mut self, secret_manager: &str, kms: &str) -> Self {
        secret_manager.trim_end_matches('/').clone_into(&mut self.secret_manager);
        kms.trim_end_matches('/').clone_into(&mut self.kms);
        self
    }

    async fn call(&self, method: Method, url: String, what: &str, body: Option<Value>) -> Result<Value> {
        let token = self.tokens.token(&[CLOUD_PLATFORM]).await?;
        let mut request =
            self.http.request(method, &url).bearer_auth(token).timeout(std::time::Duration::from_secs(15));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = self.http.send(request).await.map_err(|e| Error::Unavailable(format!("{what}: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            let message = format!("{what}: HTTP {}", status.as_u16());
            let retry = status.is_server_error() || status.as_u16() == 429;
            return Err(if retry { Error::Unavailable(message) } else { Error::Upstream(message) });
        }
        response.json().await.map_err(|_| Error::Upstream(format!("{what}: malformed response")))
    }

    /// Payload of `projects/*/secrets/*/versions/*` as text.
    pub async fn access_secret(&self, version: &str) -> Result<String> {
        let what = format!("access {version}");
        let data = self.call(Method::GET, format!("{}/{version}:access", self.secret_manager), &what, None).await?;
        let payload = &data["payload"];
        let raw = decode(&what, &payload["data"])?;
        // int64 fields travel as strings.
        let expected = match &payload["dataCrc32c"] {
            Value::String(s) => s.parse::<u64>().ok(),
            other => other.as_u64(),
        };
        if expected.is_some_and(|crc| crc != u64::from(crc32c::crc32c(&raw))) {
            return Err(Error::Upstream(format!("{what}: checksum mismatch")));
        }
        String::from_utf8(raw).map_err(|_| Error::Upstream(format!("{what}: not text")))
    }

    /// Sign a SHA-256 digest with an asymmetric key version; DER for an EC key.
    /// The private key never leaves KMS.
    pub async fn sign_sha256(&self, key_version: &str, digest: &[u8]) -> Result<Vec<u8>> {
        let what = format!("sign {key_version}");
        let body = json!({
            "digest": {"sha256": STANDARD.encode(digest)},
            "digestCrc32c": crc32c::crc32c(digest).to_string(),
        });
        let url = format!("{}/{key_version}:asymmetricSign", self.kms);
        let data = self.call(Method::POST, url, &what, Some(body)).await?;
        if data["verifiedDigestCrc32c"] == false {
            return Err(Error::Unavailable(format!("{what}: digest corrupted in transit")));
        }
        decode(&what, &data["signature"])
    }

    pub async fn public_key_pem(&self, key_version: &str) -> Result<String> {
        let what = format!("public key {key_version}");
        let data = self.call(Method::GET, format!("{}/{key_version}/publicKey", self.kms), &what, None).await?;
        let pem = data["pem"].as_str().map(str::to_owned);
        pem.ok_or_else(|| Error::Upstream(format!("{what}: malformed response")))
    }

    /// `aad` must be given again to decrypt: it ties the ciphertext to its use.
    pub async fn encrypt(&self, key: &str, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let what = format!("encrypt {key}");
        let body = json!({
            "plaintext": STANDARD.encode(plaintext),
            "additionalAuthenticatedData": STANDARD.encode(aad),
        });
        let data = self.call(Method::POST, format!("{}/{key}:encrypt", self.kms), &what, Some(body)).await?;
        decode(&what, &data["ciphertext"])
    }

    pub async fn decrypt(&self, key: &str, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>> {
        let what = format!("decrypt {key}");
        let body = json!({
            "ciphertext": STANDARD.encode(ciphertext),
            "additionalAuthenticatedData": STANDARD.encode(aad),
        });
        let data = self.call(Method::POST, format!("{}/{key}:decrypt", self.kms), &what, Some(body)).await?;
        decode(&what, &data["plaintext"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::TestServer;
    use crate::HttpOptions;

    struct Fixed;

    #[async_trait]
    impl AccessTokens for Fixed {
        async fn token(&self, _: &[&str]) -> Result<String> {
            Ok("t".into())
        }
    }

    fn client(server: &TestServer) -> GcpClient {
        GcpClient::new(HttpClient::trusted(HttpOptions::default()).unwrap(), Arc::new(Fixed))
            .with_endpoints(&server.url(), &server.url())
    }

    #[tokio::test]
    async fn reads_a_secret_and_checks_its_checksum() {
        let payload = |crc: String| json!({"payload": {"data": STANDARD.encode("s3cret"), "dataCrc32c": crc}});
        let good = TestServer::json(payload(crc32c::crc32c(b"s3cret").to_string())).await;
        assert_eq!(client(&good).access_secret("projects/p/secrets/s/versions/1").await.unwrap(), "s3cret");
        assert!(good.requests()[0].starts_with("GET /projects/p/secrets/s/versions/1:access "));
        let bad = TestServer::json(payload("1".into())).await;
        assert!(matches!(client(&bad).access_secret("v").await, Err(Error::Upstream(_))));
    }

    #[tokio::test]
    async fn sends_the_authenticated_data_with_a_ciphertext() {
        let server = TestServer::json(json!({"plaintext": STANDARD.encode("x")})).await;
        assert_eq!(client(&server).decrypt("projects/k", b"ct", b"host").await.unwrap(), b"x");
        let request = &server.requests()[0];
        assert!(request.starts_with("POST /projects/k:decrypt "), "{request}");
        assert!(request.contains(&format!(r#""additionalAuthenticatedData":"{}""#, STANDARD.encode("host"))));
    }

    #[tokio::test]
    async fn errors_name_the_resource_and_whether_to_retry() {
        let denied = client(&TestServer::status(403, json!({})).await).public_key_pem("k/1").await.unwrap_err();
        assert_eq!(denied, Error::Upstream("public key k/1: HTTP 403".into()));
        let down = client(&TestServer::status(503, json!({})).await).public_key_pem("k/1").await.unwrap_err();
        assert!(down.is_transient());
    }
}
