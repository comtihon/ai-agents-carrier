use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::Result;
use carrier_net::jws;

use super::refused;
use crate::cache::ExpiringMap;

/// Label helm puts on everything of a release.
const RELEASE_LABEL: &str = "app.kubernetes.io/instance";
const CACHE_TTL: Duration = Duration::from_secs(30);

/// The API server's verdict on a token.
#[derive(Debug, Clone, Default)]
pub struct ReviewedToken {
    pub authenticated: bool,
    pub audiences: Vec<String>,
    pub username: String,
    pub extra: BTreeMap<String, Vec<String>>,
}

/// What is known of a running pod.
#[derive(Debug, Clone, Default)]
pub struct Pod {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub labels: BTreeMap<String, String>,
    /// `<repository>@sha256:…` of each container that started.
    pub image_ids: Vec<String>,
}

/// The two Kubernetes calls the check needs.
#[async_trait]
pub trait ClusterApi: Send + Sync {
    /// `TokenReview` for one audience: signature, expiry and whether the pod
    /// the token is bound to still exists.
    async fn review_token(&self, token: &str, audience: &str) -> Result<ReviewedToken>;
    async fn pod(&self, namespace: &str, name: &str) -> Result<Pod>;
}

/// Verifies that a ServiceAccount token belongs to the pod of one helm
/// release.
pub struct PodVerifier {
    api: Arc<dyn ClusterApi>,
    audience: String,
    allowed_digests: Vec<String>,
    /// By token hash.
    verified: ExpiringMap<Vec<u8>, Pod>,
}

impl PodVerifier {
    /// `allowed_digests`: the only images agent pods may run; empty = any.
    pub fn new(api: Arc<dyn ClusterApi>, audience: impl Into<String>, allowed_digests: &[String]) -> Self {
        let allowed = allowed_digests.iter().map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()).collect();
        Self { api, audience: audience.into(), allowed_digests: allowed, verified: ExpiringMap::new(10_000) }
    }

    /// The pod `token` proves, which must be the one of `release`.
    pub async fn verify(&self, token: &str, namespace: &str, release: &str) -> Result<Pod> {
        let key = jws::sha256(token);
        let pod = match self.verified.get(&key) {
            Some(pod) => pod,
            None => {
                let pod = self.identify(token).await?;
                self.verified.insert(key, pod.clone(), CACHE_TTL);
                pod
            }
        };
        if pod.namespace != namespace {
            return Err(refused("agent pod is in the wrong namespace"));
        }
        if release.is_empty() || pod.labels.get(RELEASE_LABEL).map(String::as_str) != Some(release) {
            return Err(refused("agent pod is not the one carrier created for this run"));
        }
        let digest = |image: &String| image.split_once('@').map_or(image.clone(), |(_, d)| d.to_owned());
        let allowed = |image: &String| self.allowed_digests.contains(&digest(image));
        if !self.allowed_digests.is_empty() && (pod.image_ids.is_empty() || !pod.image_ids.iter().all(allowed)) {
            return Err(refused("agent pod runs an image that is not allow-listed"));
        }
        Ok(pod)
    }

    async fn identify(&self, token: &str) -> Result<Pod> {
        let review = self.api.review_token(token, &self.audience).await?;
        if !review.authenticated {
            return Err(refused("agent token not authenticated"));
        }
        // An API server that does not know audiences answers with none, and
        // then has not checked it.
        if !review.audiences.contains(&self.audience) {
            return Err(refused("agent token has the wrong audience"));
        }
        let account: Vec<_> = review.username.split(':').collect();
        let ["system", "serviceaccount", namespace, _] = account[..] else {
            return Err(refused("agent token is not a ServiceAccount token"));
        };
        let extra = |name: &str| {
            let values = review.extra.get(&format!("authentication.kubernetes.io/{name}"));
            values.and_then(|v| v.first()).filter(|v| !v.is_empty())
        };
        let (Some(name), Some(uid)) = (extra("pod-name"), extra("pod-uid")) else {
            return Err(refused("agent token is not bound to a pod"));
        };
        let pod = self.api.pod(namespace, name).await?;
        if pod.uid != *uid {
            return Err(refused("agent pod UID does not match its token"));
        }
        Ok(Pod { namespace: namespace.to_owned(), name: name.clone(), ..pod })
    }
}
