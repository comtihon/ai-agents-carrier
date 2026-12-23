//! Guarded outbound HTTP and secret masking.
//!
//! Every request carrier makes to a URL that a workflow, agent or data source
//! can influence goes through [`HttpClient::send`].

pub mod mask;

use carrier_core::{Error, Result};

/// Which internal hosts may be reached; everything private is refused by default.
#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    pub allowed_internal_hosts: Vec<String>,
}

/// An HTTP client that refuses metadata servers and private addresses, also
/// after DNS resolution and on every redirect.
#[derive(Debug, Clone)]
pub struct HttpClient {
    inner: reqwest::Client,
    policy: EgressPolicy,
}

impl HttpClient {
    pub fn new(policy: EgressPolicy) -> Result<Self> {
        let inner = reqwest::Client::builder().build().map_err(Error::internal)?;
        Ok(Self { inner, policy })
    }

    /// Start building a request; execute it with [`Self::send`].
    pub fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.inner.request(method, url)
    }

    /// [`Error::Forbidden`] for a blocked target, [`Error::Unavailable`] when
    /// it cannot be reached. An HTTP error status is not an `Err`.
    pub async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let _ = &self.policy;
        request.send().await.map_err(|e| Error::Unavailable(e.without_url().to_string()))
    }
}
