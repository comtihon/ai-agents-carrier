use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::{json, Error, Object, Result, Value};
use chrono::{DateTime, Utc};
use reqwest::{Method, RequestBuilder};
use serde::Deserialize;

use super::{AccessTokens, CLOUD_PLATFORM, IAM};
use crate::client::HttpClient;
use crate::jws::RsaSigner;
use crate::token_cache::TokenCache;

const REFRESH_BEFORE: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// Where Application Default Credentials are looked for, in this order: the
/// named file, the gcloud user credentials, the metadata server.
#[derive(Debug, Clone)]
pub struct AdcConfig {
    pub credentials_file: Option<PathBuf>,
    pub user_credentials_file: Option<PathBuf>,
    /// Base URL of the metadata server.
    pub metadata_url: String,
}

impl AdcConfig {
    /// From the standard variables: `GOOGLE_APPLICATION_CREDENTIALS`,
    /// `CLOUDSDK_CONFIG` / `APPDATA` / `HOME`, `GCE_METADATA_HOST`.
    pub fn from_lookup(var: impl Fn(&str) -> Option<String>) -> Self {
        let var = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        let gcloud = var("CLOUDSDK_CONFIG")
            .map(PathBuf::from)
            .or_else(|| var("APPDATA").map(|dir| Path::new(&dir).join("gcloud")))
            .or_else(|| var("HOME").map(|dir| Path::new(&dir).join(".config/gcloud")));
        Self {
            credentials_file: var("GOOGLE_APPLICATION_CREDENTIALS").map(PathBuf::from),
            user_credentials_file: gcloud.map(|dir| dir.join("application_default_credentials.json")),
            metadata_url: format!(
                "http://{}",
                var("GCE_METADATA_HOST").unwrap_or_else(|| "metadata.google.internal".into())
            ),
        }
    }

    /// The credentials found, and the file they are from.
    pub(super) async fn credentials(&self) -> Result<(Credentials, Option<&Path>)> {
        let user_file = self.user_credentials_file.as_ref();
        let file = match (&self.credentials_file, user_file) {
            (Some(named), _) => named,
            (None, Some(user)) if tokio::fs::try_exists(user).await.unwrap_or(false) => user,
            _ => return Ok((Credentials::Metadata, None)),
        };
        let shown = file.display();
        let text = tokio::fs::read(file)
            .await
            .map_err(|e| Error::Unavailable(format!("cannot read Google credentials {shown}: {e}")))?;
        // serde_json's messages can quote values; say only what kind it is.
        let credentials = serde_json::from_slice(&text).map_err(|_| {
            let kind = serde_json::from_slice::<Value>(&text).ok().and_then(|v| v["type"].as_str().map(str::to_owned));
            Error::Unavailable(format!(
                "Google credentials {shown} (type {}) cannot be used; expected a complete service_account or \
                 authorized_user file, or run with Workload Identity",
                kind.as_deref().unwrap_or("unknown")
            ))
        })?;
        Ok((credentials, Some(file)))
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Credentials {
    ServiceAccount {
        client_email: String,
        private_key: String,
        private_key_id: Option<String>,
        token_uri: Option<String>,
    },
    AuthorizedUser {
        client_id: String,
        client_secret: String,
        refresh_token: String,
        token_uri: Option<String>,
    },
    #[serde(skip)]
    Metadata,
}

/// Access tokens of carrier's own Google identity.
#[derive(Debug)]
pub struct AdcTokens {
    http: HttpClient,
    config: AdcConfig,
    cache: TokenCache<String>,
}

impl AdcTokens {
    /// `http` must be a [`HttpClient::trusted`] one: the guarded client
    /// refuses the metadata server. Nothing is contacted until a token is
    /// asked for.
    pub fn new(http: HttpClient, config: AdcConfig) -> Self {
        Self { http, config, cache: TokenCache::new(REFRESH_BEFORE) }
    }

    async fn mint(&self, scope: &str) -> Result<(String, Duration)> {
        let request = match self.config.credentials().await?.0 {
            Credentials::Metadata => self
                .http
                .request(
                    Method::GET,
                    &format!("{}/computeMetadata/v1/instance/service-accounts/default/token", self.config.metadata_url),
                )
                .query(&[("scopes", scope.replace(' ', ","))])
                .header("Metadata-Flavor", "Google"),
            Credentials::ServiceAccount { client_email, private_key, private_key_id, token_uri } => {
                let token_uri = token_uri.as_deref().unwrap_or(TOKEN_URI);
                let now = Utc::now().timestamp();
                let claims =
                    json!({"iss": client_email, "scope": scope, "aud": token_uri, "iat": now, "exp": now + 3600});
                let mut header = Object::new();
                header.insert("typ".into(), "JWT".into());
                if let Some(id) = private_key_id {
                    header.insert("kid".into(), id.into());
                }
                let assertion = RsaSigner::from_pem(&private_key)?.sign(header, &claims)?;
                self.http
                    .request(Method::POST, token_uri)
                    .form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)])
            }
            Credentials::AuthorizedUser { client_id, client_secret, refresh_token, token_uri } => {
                self.http.request(Method::POST, token_uri.as_deref().unwrap_or(TOKEN_URI)).form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", &client_id),
                    ("client_secret", &client_secret),
                    ("refresh_token", &refresh_token),
                ])
            }
        };
        let data = fetch(&self.http, request).await.map_err(|why| {
            Error::Unavailable(format!(
                "Could not obtain a Google access token from Application Default Credentials ({why}). The service must \
                 run with a Google identity (Workload Identity / Cloud Run service account)."
            ))
        })?;
        let token = data["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| Error::Unavailable("Application Default Credentials returned no access token".into()))?;
        Ok((token.to_owned(), Duration::from_secs(data["expires_in"].as_u64().unwrap_or(3000))))
    }
}

/// The JSON answer, or a reason without any part of it.
async fn fetch(http: &HttpClient, request: RequestBuilder) -> Result<Value, String> {
    let response = http.send(request.timeout(TIMEOUT)).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    response.json().await.map_err(|_| "malformed response".to_owned())
}

#[async_trait]
impl AccessTokens for AdcTokens {
    async fn token(&self, scopes: &[&str]) -> Result<String> {
        let mut scopes = scopes.to_vec();
        scopes.sort_unstable();
        let scope = scopes.join(" ");
        self.cache.get(scope.clone(), || self.mint(&scope)).await
    }
}

/// Tokens of a second, keyless service account that `source` may impersonate.
///
/// Needed for the Workspace APIs: the metadata server's own token is
/// cloud-platform-scoped, which Sheets and Drive refuse.
pub struct Impersonated {
    http: HttpClient,
    source: Arc<dyn AccessTokens>,
    subject: String,
    endpoint: String,
    cache: TokenCache<String>,
}

impl Impersonated {
    pub fn new(http: HttpClient, source: Arc<dyn AccessTokens>, subject: &str) -> Self {
        Self { http, source, subject: subject.to_owned(), endpoint: IAM.into(), cache: TokenCache::new(REFRESH_BEFORE) }
    }

    /// Talk to another endpoint (an emulator).
    pub fn with_endpoint(mut self, endpoint: &str) -> Self {
        endpoint.trim_end_matches('/').clone_into(&mut self.endpoint);
        self
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }

    async fn mint(&self, scopes: &[&str]) -> Result<(String, Duration)> {
        let own = self.source.token(&[CLOUD_PLATFORM]).await?;
        let url = format!("{}/projects/-/serviceAccounts/{}:generateAccessToken", self.endpoint, self.subject);
        let body = json!({"scope": scopes, "lifetime": "3600s"});
        let request = self.http.request(Method::POST, &url).bearer_auth(own).json(&body);
        let data = fetch(&self.http, request).await.map_err(|why| {
            Error::Unavailable(format!(
                "Could not impersonate '{}': {why}. The backend's own service account needs \
                 roles/iam.serviceAccountTokenCreator on it.",
                self.subject
            ))
        })?;
        let token = data["accessToken"]
            .as_str()
            .ok_or_else(|| Error::Unavailable(format!("Impersonating '{}' returned no access token", self.subject)))?;
        let expiry = data["expireTime"].as_str().and_then(|t| t.parse::<DateTime<Utc>>().ok());
        let lifetime = expiry.and_then(|t| (t - Utc::now()).to_std().ok()).unwrap_or(Duration::from_secs(3600));
        Ok((token.to_owned(), lifetime))
    }
}

#[async_trait]
impl AccessTokens for Impersonated {
    async fn token(&self, scopes: &[&str]) -> Result<String> {
        let mut scopes = scopes.to_vec();
        scopes.sort_unstable();
        self.cache.get(scopes.join(" "), || self.mint(&scopes)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::TestServer;
    use crate::HttpOptions;

    fn http() -> HttpClient {
        HttpClient::trusted(HttpOptions::default()).unwrap()
    }

    fn tokens(server: &TestServer, file: Option<PathBuf>) -> AdcTokens {
        let config = AdcConfig { credentials_file: file, user_credentials_file: None, metadata_url: server.url() };
        AdcTokens::new(http(), config)
    }

    #[tokio::test]
    async fn asks_the_metadata_server_once_per_scope_set() {
        let server = TestServer::json(json!({"access_token": "ya29.metadata-token", "expires_in": 3599})).await;
        let tokens = tokens(&server, None);
        for _ in 0..2 {
            assert_eq!(tokens.token(&["b", "a"]).await.unwrap(), "ya29.metadata-token");
        }
        assert_eq!(tokens.token(&["a", "b"]).await.unwrap(), "ya29.metadata-token");
        let seen = server.requests();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("GET /computeMetadata/v1/instance/service-accounts/default/token?scopes=a%2Cb "));
        assert!(seen[0].to_lowercase().contains("metadata-flavor: google"));
    }

    #[tokio::test]
    async fn refreshes_user_credentials_and_hides_broken_ones() {
        let server = TestServer::json(json!({"access_token": "user-token-1", "expires_in": 3599})).await;
        let dir = std::env::temp_dir().join(format!("carrier-adc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("adc.json");
        let content = json!({
            "type": "authorized_user", "client_id": "c", "client_secret": "s", "refresh_token": "r",
            "token_uri": server.url(),
        });
        std::fs::write(&file, content.to_string()).unwrap();
        assert_eq!(tokens(&server, Some(file.clone())).token(&["a"]).await.unwrap(), "user-token-1");
        assert!(server.requests()[0].contains("grant_type=refresh_token&client_id=c&client_secret=s&refresh_token=r"));

        std::fs::write(&file, r#"{"type": "external_account", "secret": "do-not-quote"}"#).unwrap();
        let error = tokens(&server, Some(file)).token(&["a"]).await.unwrap_err().to_string();
        assert!(error.contains("type external_account") && !error.contains("do-not-quote"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct Fixed;

    #[async_trait]
    impl AccessTokens for Fixed {
        async fn token(&self, _: &[&str]) -> Result<String> {
            Ok("own-token".into())
        }
    }

    #[tokio::test]
    async fn impersonates_with_explicit_scopes() {
        let answer = json!({"accessToken": "impersonated-1", "expireTime": "2999-01-01T00:00:00Z"});
        let server = TestServer::json(answer).await;
        let subject = Impersonated::new(http(), Arc::new(Fixed), "sheets@p.iam").with_endpoint(&server.url());
        assert_eq!(subject.token(&["z", "a"]).await.unwrap(), "impersonated-1");
        let request = &server.requests()[0];
        assert!(request.starts_with("POST /projects/-/serviceAccounts/sheets@p.iam:generateAccessToken "), "{request}");
        assert!(request.contains("own-token") && request.contains(r#""scope":["a","z"]"#), "{request}");
    }

    #[tokio::test]
    async fn explains_a_refused_impersonation() {
        let server = TestServer::status(403, json!({"error": "secret detail"})).await;
        let subject = Impersonated::new(http(), Arc::new(Fixed), "x@p.iam").with_endpoint(&server.url());
        let error = subject.token(&["a"]).await.unwrap_err().to_string();
        assert!(error.contains("HTTP 403") && error.contains("serviceAccountTokenCreator"), "{error}");
        assert!(!error.contains("secret detail"));
    }
}
