//! Proof that a request comes from the agent a grant was issued to.
//!
//! A grant names its agent in `cnf`. A pod proves itself with a projected
//! ServiceAccount token ([`pod`]), a machine with a signature of its device
//! key over each request ([`proof`]).

mod kubernetes;
mod pod;
mod proof;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::KeyValueStore;
use carrier_core::{Error, Object, Result, Value};
use serde::Deserialize;

pub use kubernetes::KubernetesApi;
pub use pod::{ClusterApi, Pod, PodVerifier, ReviewedToken};
pub use proof::{jwk_thumbprint, normalize_public_jwk, ProofVerifier, SignedRequest};

/// Header with an agent pod's ServiceAccount token.
pub const POD_TOKEN_HEADER: &str = "x-carrier-agent-token";
/// Header with a runner's request proof.
pub const PROOF_HEADER: &str = "x-carrier-proof";

fn refused(why: impl Into<String>) -> Error {
    Error::Unauthorized(why.into())
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Binding {
    Pod {
        #[serde(default)]
        namespace: String,
        #[serde(default)]
        release: String,
    },
    Runner {
        /// Runner id to device key thumbprint.
        #[serde(default)]
        runners: BTreeMap<String, Option<String>>,
    },
}

/// The request a grant arrived with.
#[derive(Debug, Clone, Copy)]
pub struct Presented<'a> {
    /// The grant as sent.
    pub token: &'a str,
    pub method: &'a str,
    /// What the client addressed; see [`public_url`].
    pub url: &'a str,
    /// [`POD_TOKEN_HEADER`].
    pub pod_token: Option<&'a str>,
    /// [`PROOF_HEADER`].
    pub proof: Option<&'a str>,
}

/// Enforces the sender binding of every kind of grant.
pub struct SenderCheck {
    /// Off: a request without a proof passes, one with a wrong proof does not.
    required: bool,
    pods: Option<Arc<PodVerifier>>,
    proofs: ProofVerifier,
}

impl SenderCheck {
    /// `pods` is `None` outside Kubernetes. `proof_max_age` bounds how far a
    /// runner's clock may be off. `nonces` must be shared by all replicas.
    pub fn new(
        required: bool,
        pods: Option<Arc<PodVerifier>>,
        proof_max_age: Duration,
        nonces: Arc<dyn KeyValueStore>,
    ) -> Self {
        Self { required, pods, proofs: ProofVerifier::new(proof_max_age, nonces) }
    }

    /// Who sent the request, for logs: `pod:<namespace>/<name>`,
    /// `runner:<id>` or `unverified`.
    pub async fn check(&self, cnf: &Object, request: Presented<'_>) -> Result<String> {
        // A binding that cannot be read must not count as "not bound".
        let binding = match cnf.is_empty() {
            true => None,
            false => Some(
                serde_json::from_value(Value::Object(cnf.clone()))
                    .map_err(|_| refused("this grant has an unknown sender binding"))?,
            ),
        };
        match binding {
            Some(Binding::Pod { namespace, release }) => match (request.pod_token, &self.pods) {
                (Some(token), Some(pods)) => {
                    let pod = pods.verify(token, &namespace, &release).await?;
                    Ok(format!("pod:{}/{}", pod.namespace, pod.name))
                }
                (Some(_), None) => Err(Error::Unavailable("agent pods cannot be verified outside Kubernetes".into())),
                (None, _) if self.required => Err(refused("this grant needs the agent pod's identity token")),
                (None, _) => Ok("unverified".into()),
            },
            Some(Binding::Runner { runners }) => match request.proof {
                Some(proof) => {
                    let signed = SignedRequest { token: request.token, method: request.method, url: request.url };
                    let known = |key: &str| runners.values().flatten().any(|t| !t.is_empty() && t == key);
                    let thumbprint = self.proofs.verify(proof, &signed, known).await?;
                    let runner = runners.iter().find(|(_, t)| t.as_ref() == Some(&thumbprint));
                    Ok(format!("runner:{}", runner.map_or("?", |(id, _)| id)))
                }
                None if self.required => {
                    Err(refused("this grant needs a request proof signed with the runner's device key"))
                }
                None => Ok("unverified".into()),
            },
            None if self.required => Err(refused("this grant is not bound to a verifiable agent identity")),
            None => Ok("unverified".into()),
        }
    }
}

/// The URL a client addressed, from what the server sees. Behind an ingress
/// the forwarded scheme and host are the client's.
pub fn public_url(header: impl Fn(&str) -> Option<String>, scheme: &str, path: &str) -> String {
    let first = |value: String| value.split(',').next().unwrap_or_default().trim().to_owned();
    let present = |name: &str| header(name).map(first).filter(|v| !v.is_empty());
    let scheme = present("x-forwarded-proto").unwrap_or_else(|| scheme.to_owned());
    let host = present("x-forwarded-host").or_else(|| present("host")).unwrap_or_default();
    format!("{scheme}://{host}{path}")
}

#[cfg(test)]
mod tests;
