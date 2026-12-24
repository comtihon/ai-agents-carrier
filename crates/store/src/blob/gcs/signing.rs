//! Signed URLs of Cloud Storage, version 4:
//! <https://cloud.google.com/storage/docs/authentication/canonical-requests>.

use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::SignedMethod;
use carrier_core::{Error, Result};
use carrier_net::gcp::{service_account_signer, AccessTokens, AdcConfig, ServiceAccountSigner};
use carrier_net::{jws, HttpClient};
use chrono::{DateTime, Utc};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use super::ENDPOINT;

/// The longest Google accepts.
pub(super) const MAX_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const ALGORITHM: &str = "GOOG4-RSA-SHA256";
const IN_QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
const IN_PATH: &AsciiSet = &IN_QUERY.remove(b'/');

/// What a URL gives access to.
#[derive(Debug, Clone, Copy)]
pub struct SignRequest<'a> {
    pub bucket: &'a str,
    /// The full object name, taken as it is.
    pub object: &'a str,
    pub method: SignedMethod,
    /// At most seven days.
    pub ttl: Duration,
    /// For `Get` the type the object is served with, for `Put` the
    /// `content-type` header the upload must send.
    pub content_type: Option<&'a str>,
    /// For `Get`: the name a browser saves the object under.
    pub filename: Option<&'a str>,
}

/// Signs URLs of objects in any bucket carrier's identity may access.
#[derive(Clone)]
pub struct GcsUrlSigner {
    signer: Arc<dyn ServiceAccountSigner>,
    endpoint: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
        // Writing to a string cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// A name inside a quoted header parameter.
fn attachment(filename: &str) -> String {
    let name = filename.replace(|c: char| c.is_control() || matches!(c, '"' | '\\'), "_");
    format!("attachment; filename=\"{name}\"")
}

impl GcsUrlSigner {
    pub fn new(signer: Arc<dyn ServiceAccountSigner>) -> Self {
        Self { signer, endpoint: ENDPOINT.into() }
    }

    /// The signer Application Default Credentials amount to: the key of a
    /// service account file, else IAM as the account of the metadata server.
    /// `None` for a person's credentials, which cannot sign. `http` must be a
    /// [`HttpClient::trusted`] one, `tokens` those of the same `adc`.
    pub async fn discover(http: HttpClient, tokens: Arc<dyn AccessTokens>, adc: &AdcConfig) -> Result<Option<Self>> {
        Ok(service_account_signer(http, tokens, adc).await?.map(Self::new))
    }

    /// Sign URLs of another endpoint (an emulator).
    pub fn with_endpoint(self, endpoint: &str) -> Self {
        Self { endpoint: endpoint.trim_end_matches('/').to_owned(), ..self }
    }

    /// The URL is a credential: do not log it.
    pub async fn sign(&self, request: &SignRequest<'_>) -> Result<String> {
        self.sign_at(request, Utc::now()).await
    }

    pub(super) async fn sign_at(&self, request: &SignRequest<'_>, now: DateTime<Utc>) -> Result<String> {
        let name = format!("gs://{}/{}", request.bucket, request.object);
        let invalid = |why: &str| Error::Invalid(format!("cannot sign a URL for {name}: {why}"));
        if request.bucket.is_empty() || request.object.is_empty() {
            return Err(invalid("the bucket or the object is missing"));
        }
        if request.ttl.as_secs() == 0 || request.ttl > MAX_TTL {
            return Err(invalid("it must be valid for one second to seven days"));
        }
        let content_type = request.content_type.filter(|t| !t.is_empty());
        if content_type.is_some_and(|t| t.trim() != t || t.contains("  ") || t.chars().any(char::is_control)) {
            return Err(invalid("the content type is malformed"));
        }
        let endpoint = url::Url::parse(&self.endpoint).map_err(|e| invalid(&format!("bad storage endpoint: {e}")))?;
        let host = endpoint.host_str().ok_or_else(|| invalid("the storage endpoint has no host"))?;

        let mut headers = vec![("host", host)];
        let mut answer = Vec::new();
        match request.method {
            SignedMethod::Get => {
                answer.extend(request.filename.map(|name| ("response-content-disposition", attachment(name))));
                answer.extend(content_type.map(|kind| ("response-content-type", kind.to_owned())));
            }
            SignedMethod::Put => headers.extend(content_type.map(|kind| ("content-type", kind))),
        }
        headers.sort_unstable();
        let names = headers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(";");

        let time = now.format("%Y%m%dT%H%M%SZ").to_string();
        let scope = format!("{}/auto/storage/goog4_request", now.format("%Y%m%d"));
        let mut query = vec![
            ("X-Goog-Algorithm", ALGORITHM.to_owned()),
            ("X-Goog-Credential", format!("{}/{scope}", self.signer.email().await?)),
            ("X-Goog-Date", time.clone()),
            ("X-Goog-Expires", request.ttl.as_secs().to_string()),
            ("X-Goog-SignedHeaders", names.clone()),
        ];
        query.extend(answer);
        query.sort_unstable();
        let encoded = query.iter().map(|(name, value)| format!("{name}={}", utf8_percent_encode(value, IN_QUERY)));
        let query = encoded.collect::<Vec<_>>().join("&");
        let path = format!(
            "/{}/{}",
            utf8_percent_encode(request.bucket, IN_QUERY),
            utf8_percent_encode(request.object, IN_PATH)
        );

        let verb = match request.method {
            SignedMethod::Get => "GET",
            SignedMethod::Put => "PUT",
        };
        let headers: String = headers.iter().map(|(name, value)| format!("{name}:{value}\n")).collect();
        let canonical = format!("{verb}\n{path}\n{query}\n{headers}\n{names}\nUNSIGNED-PAYLOAD");
        let message = format!("{ALGORITHM}\n{time}\n{scope}\n{}", hex(&jws::sha256(canonical)));
        let signature = hex(&self.signer.sign(message.as_bytes()).await?);
        Ok(format!("{}{path}?{query}&X-Goog-Signature={signature}", self.endpoint))
    }
}

#[cfg(test)]
mod tests;
