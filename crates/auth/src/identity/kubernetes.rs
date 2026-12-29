use std::path::PathBuf;

use async_trait::async_trait;
use carrier_core::{json, Error, Result, Value};
use carrier_net::HttpClient;
use carrier_net::HttpOptions;
use reqwest::Method;
use serde::Deserialize;

use super::pod::{ClusterApi, Pod, ReviewedToken};
use super::refused;

const ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// The API server of the cluster carrier runs in, as carrier's own
/// ServiceAccount. Needs `create` on `tokenreviews` and `get` on pods.
pub struct KubernetesApi {
    http: HttpClient,
    url: String,
    /// Read for every call: the kubelet rotates it.
    token_file: PathBuf,
}

impl KubernetesApi {
    /// `None` outside a cluster (`KUBERNETES_SERVICE_HOST` unset).
    pub async fn in_cluster(var: impl Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let Some(host) = var("KUBERNETES_SERVICE_HOST").filter(|h| !h.is_empty()) else { return Ok(None) };
        let port = var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|| "443".into());
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        let ca = tokio::fs::read(format!("{ACCOUNT_DIR}/ca.crt")).await;
        let ca = ca.map_err(|e| Error::Unavailable(format!("cannot read the cluster CA: {e}")))?;
        let http = HttpClient::trusted(HttpOptions { root_ca_pem: Some(ca), ..HttpOptions::default() })?;
        Ok(Some(Self::new(http, format!("https://{host}:{port}"), format!("{ACCOUNT_DIR}/token").into())))
    }

    /// `http` must trust the server's certificate.
    pub fn new(http: HttpClient, url: String, token_file: PathBuf) -> Self {
        Self { http, url, token_file }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Result<(u16, Value)> {
        let token = tokio::fs::read_to_string(&self.token_file).await;
        let token =
            token.map_err(|e| Error::Unavailable(format!("cannot read carrier's ServiceAccount token: {e}")))?;
        let mut request = self.http.request(method, &format!("{}{path}", self.url)).bearer_auth(token.trim());
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = self.http.send(request).await?;
        let status = response.status().as_u16();
        if !matches!(status, 200 | 201 | 404) {
            return Err(Error::Unavailable(format!("the Kubernetes API answered {status} to {path}")));
        }
        Ok((status, response.json().await.map_err(|_| unreadable())?))
    }
}

fn unreadable() -> Error {
    Error::Unavailable("the Kubernetes API sent an unreadable answer".into())
}

/// A DNS label or subdomain; anything else must not get into a path.
fn is_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.')) && text != ".."
}

#[async_trait]
impl ClusterApi for KubernetesApi {
    async fn review_token(&self, token: &str, audience: &str) -> Result<ReviewedToken> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct User {
            username: String,
            extra: std::collections::BTreeMap<String, Vec<String>>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Status {
            authenticated: bool,
            audiences: Vec<String>,
            user: User,
        }
        let review = json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "spec": {"token": token, "audiences": [audience]},
        });
        let (_, mut answer) =
            self.call(Method::POST, "/apis/authentication.k8s.io/v1/tokenreviews", Some(review)).await?;
        let status: Status = serde_json::from_value(answer["status"].take()).map_err(|_| unreadable())?;
        Ok(ReviewedToken {
            authenticated: status.authenticated,
            audiences: status.audiences,
            username: status.user.username,
            extra: status.user.extra,
        })
    }

    async fn pod(&self, namespace: &str, name: &str) -> Result<Pod> {
        if !is_name(namespace) || !is_name(name) {
            return Err(refused("agent token names an invalid pod"));
        }
        let (status, pod) =
            self.call(Method::GET, &format!("/api/v1/namespaces/{namespace}/pods/{name}"), None).await?;
        if status == 404 {
            return Err(refused("agent pod does not exist any more"));
        }
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let labels = pod["metadata"]["labels"].as_object().into_iter().flatten();
        let containers = pod["status"]["containerStatuses"].as_array().into_iter().flatten();
        Ok(Pod {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            uid: text(&pod["metadata"]["uid"]),
            labels: labels.map(|(k, v)| (k.clone(), text(v))).collect(),
            image_ids: containers.map(|c| text(&c["imageID"])).filter(|i| !i.is_empty()).collect(),
        })
    }
}
