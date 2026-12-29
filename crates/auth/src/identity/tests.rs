use std::sync::Mutex;

use async_trait::async_trait;
use carrier_core::json;
use carrier_net::jws;
use chrono::Utc;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

use super::*;
use crate::testing::{joined, vectors};

const URL: &str = "https://carrier.example/mcp/proxy/github";
const MAX_AGE: Duration = Duration::from_secs(120);

/// A machine's key.
struct Device(EcdsaKeyPair);

impl Device {
    fn new() -> Self {
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        Self(EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, key.as_ref(), &random).unwrap())
    }

    fn jwk(&self) -> Object {
        let point = self.0.public_key().as_ref();
        object(json!({"kty": "EC", "crv": "P-256", "x": jws::encode(&point[1..33]), "y": jws::encode(&point[33..])}))
    }

    fn sign(&self, header: &Value, claims: &Value) -> String {
        let input = jws::signing_input(header, claims);
        let signature = self.0.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        jws::attach(&input, signature.as_ref())
    }

    /// A proof for `grant`, with `changes` made to its claims.
    fn proof(&self, changes: Value) -> String {
        let mut claims = json!({
            "htm": "POST", "htu": URL, "iat": Utc::now().timestamp(),
            "jti": uuid::Uuid::new_v4().to_string(), "ath": jws::encode(jws::sha256("grant")),
        });
        claims.as_object_mut().unwrap().extend(object(changes));
        self.sign(&json!({"typ": "carrier-proof+jwt", "alg": "ES256", "jwk": self.jwk()}), &claims)
    }

    fn cnf(&self) -> Object {
        object(json!({"kind": "runner", "runners": {"r0": null, "r1": jwk_thumbprint(&self.jwk()).unwrap()}}))
    }
}

fn nonces() -> Arc<dyn KeyValueStore> {
    Arc::new(carrier_store::memory::MemoryKeyValueStore::default())
}

fn object(value: Value) -> Object {
    serde_json::from_value(value).unwrap()
}

fn presented<'a>(proof: Option<&'a str>, pod_token: Option<&'a str>) -> Presented<'a> {
    Presented { token: "grant", method: "POST", url: URL, pod_token, proof }
}

fn why<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::Unauthorized(why)) => why,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn agrees_with_the_python_implementation_on_thumbprints_and_proofs() {
    let vectors = vectors();
    let expected = vectors["device"]["thumbprint"].as_str().unwrap();
    assert_eq!(jwk_thumbprint(&object(vectors["device"]["jwk"].clone())).unwrap(), expected);
    // Made in 2023.
    let verifier = ProofVerifier::new(Duration::from_secs(100 * 365 * 24 * 3600), nonces());
    let request = SignedRequest { token: "grant", method: "POST", url: URL };
    let proof = joined(&vectors["proof"]);
    assert_eq!(verifier.verify(&proof, &request, |t| t == expected).await.unwrap(), expected);
}

#[test]
fn only_public_p256_keys_are_device_keys() {
    let jwk = Device::new().jwk();
    let with = |changes: Value| {
        let mut jwk = jwk.clone();
        jwk.extend(object(changes));
        jwk
    };
    let normalized = normalize_public_jwk(&with(json!({"kid": "x", "use": "sig"}))).unwrap();
    assert_eq!(normalized, jwk, "other members are dropped");
    for (changes, why) in [
        (json!({"d": "secret"}), "private material"),
        (json!({"crv": "P-384"}), "EC P-256"),
        (json!({"kty": "RSA"}), "EC P-256"),
        (json!({"x": "AA"}), "malformed"),
        (json!({"y": null}), "malformed"),
    ] {
        let error = normalize_public_jwk(&with(changes)).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        assert!(!error.contains("secret"));
    }
}

#[tokio::test]
async fn a_runner_proves_each_request_with_its_device_key() {
    let device = Device::new();
    let check = SenderCheck::new(true, None, MAX_AGE, nonces());
    let proof = device.proof(json!({}));
    assert_eq!(check.check(&device.cnf(), presented(Some(&proof), None)).await.unwrap(), "runner:r1");
    assert_eq!(why(check.check(&device.cnf(), presented(Some(&proof), None)).await), "proof replayed");

    // Query, trailing slash and the case of the method do not count.
    let proof = device.proof(json!({"htu": format!("{URL}/?x=1"), "htm": "post"}));
    check.check(&device.cnf(), presented(Some(&proof), None)).await.unwrap();
}

#[tokio::test]
async fn a_wrong_proof_is_refused_even_where_none_is_required() {
    let device = Device::new();
    let now = Utc::now().timestamp();
    let header = |jwk: Object, typ: &str| json!({"typ": typ, "alg": "ES256", "jwk": jwk});
    let forged = Device::new().sign(&header(device.jwk(), "carrier-proof+jwt"), &json!({"iat": now}));
    let cases = [
        ("junk".to_owned(), "malformed proof"),
        (device.sign(&header(device.jwk(), "JWT"), &json!({})), "must be an ES256 carrier-proof+jwt"),
        (device.sign(&json!({"typ": "carrier-proof+jwt", "alg": "HS256"}), &json!({})), "must be an ES256"),
        (device.sign(&json!({"typ": "carrier-proof+jwt", "alg": "ES256"}), &json!({})), "must be an EC P-256"),
        (Device::new().proof(json!({})), "not the one this grant is bound to"),
        (forged, "bad proof signature"),
        (device.proof(json!({"iat": now - 1000})), "stale proof"),
        (device.proof(json!({"iat": now + 1000})), "stale proof"),
        (device.proof(json!({"iat": null})), "stale proof"),
        (device.proof(json!({"htm": "GET"})), "another method"),
        (device.proof(json!({"htu": "https://evil.example/mcp/proxy/github"})), "another URL"),
        (device.proof(json!({"ath": "x"})), "another grant"),
        (device.proof(json!({"jti": ""})), "replayed"),
    ];
    for required in [true, false] {
        let check = SenderCheck::new(required, None, MAX_AGE, nonces());
        for (proof, expected) in &cases {
            let error = why(check.check(&device.cnf(), presented(Some(proof), None)).await);
            assert!(error.contains(expected), "{error} / {expected}");
        }
    }
}

#[tokio::test]
async fn a_missing_proof_passes_only_where_none_is_required() {
    let pod = object(json!({"kind": "pod", "namespace": "ns", "release": "rel"}));
    for (cnf, expected) in [
        (Device::new().cnf(), "this grant needs a request proof signed with the runner's device key"),
        (pod, "this grant needs the agent pod's identity token"),
        (Object::new(), "this grant is not bound to a verifiable agent identity"),
    ] {
        let lenient = SenderCheck::new(false, None, MAX_AGE, nonces());
        assert_eq!(lenient.check(&cnf, presented(None, None)).await.unwrap(), "unverified");
        let strict = SenderCheck::new(true, None, MAX_AGE, nonces());
        assert_eq!(why(strict.check(&cnf, presented(None, None)).await), expected);
    }
    let unknown = object(json!({"kind": "passport"}));
    let lenient = SenderCheck::new(false, None, MAX_AGE, nonces());
    assert!(why(lenient.check(&unknown, presented(None, None)).await).contains("unknown sender binding"));
}

#[tokio::test]
async fn a_proof_is_no_good_for_another_replica() {
    let device = Device::new();
    let shared = nonces();
    let [one, other] = [(); 2].map(|()| SenderCheck::new(true, None, MAX_AGE, shared.clone()));
    let proof = device.proof(json!({}));
    one.check(&device.cnf(), presented(Some(&proof), None)).await.unwrap();
    assert_eq!(why(other.check(&device.cnf(), presented(Some(&proof), None)).await), "proof replayed");
    // Its nonce says nothing about another machine's.
    let nonce = json!({"jti": "same"});
    let second = Device::new();
    one.check(&device.cnf(), presented(Some(&device.proof(nonce.clone())), None)).await.unwrap();
    one.check(&second.cnf(), presented(Some(&second.proof(nonce)), None)).await.unwrap();
}

/// Answers `set_once` with `answer`; records the calls. Nothing else is asked.
struct Recorder {
    answer: Result<bool>,
    calls: Mutex<Vec<(String, Option<Duration>)>>,
}

#[async_trait]
impl KeyValueStore for Recorder {
    async fn set_once(&self, _: &str, key: &str, _: Value, ttl: Option<Duration>) -> Result<bool> {
        self.calls.lock().unwrap().push((key.into(), ttl));
        self.answer.clone()
    }
    async fn get(&self, _: &str, _: &str) -> Result<Option<Value>> {
        panic!("a second round trip")
    }
    async fn set(&self, _: &str, _: &str, _: Value, _: Option<Duration>) -> Result<()> {
        panic!("a second round trip")
    }
    async fn take(&self, _: &str, _: &str) -> Result<Option<Value>> {
        panic!("a second round trip")
    }
    async fn delete(&self, _: &str, _: &str) -> Result<bool> {
        panic!("a second round trip")
    }
    async fn keys(&self, _: &str) -> Result<Vec<String>> {
        panic!("a second round trip")
    }
}

#[tokio::test]
async fn without_the_store_no_proof_is_accepted() {
    let device = Device::new();
    for required in [true, false] {
        let down = Err(Error::Unavailable("mongodb://user:pw@db is down".into()));
        let store = Arc::new(Recorder { answer: down, calls: Mutex::default() });
        let check = SenderCheck::new(required, None, MAX_AGE, store.clone());
        let error = check.check(&device.cnf(), presented(Some(&device.proof(json!({}))), None)).await.unwrap_err();
        assert!(matches!(&error, Error::Unavailable(why) if !why.contains("mongodb")), "{error}");
        // A wrong one does not even get there.
        check.check(&device.cnf(), presented(Some(&device.proof(json!({"ath": "x"}))), None)).await.unwrap_err();
        assert_eq!(store.calls.lock().unwrap().len(), 1);
    }
}

struct Cluster {
    review: Mutex<ReviewedToken>,
    pod: Pod,
    reviews: Mutex<u32>,
}

#[async_trait]
impl ClusterApi for Cluster {
    async fn review_token(&self, _: &str, audience: &str) -> Result<ReviewedToken> {
        assert_eq!(audience, "carrier");
        *self.reviews.lock().unwrap() += 1;
        Ok(self.review.lock().unwrap().clone())
    }

    async fn pod(&self, namespace: &str, name: &str) -> Result<Pod> {
        assert_eq!((namespace, name), ("ns", "pod-1"));
        Ok(self.pod.clone())
    }
}

fn review() -> ReviewedToken {
    let extra = |name: &str, value: &str| (format!("authentication.kubernetes.io/{name}"), vec![value.to_owned()]);
    ReviewedToken {
        authenticated: true,
        audiences: vec!["carrier".into()],
        username: "system:serviceaccount:ns:agent".into(),
        extra: [extra("pod-name", "pod-1"), extra("pod-uid", "u1")].into(),
    }
}

fn cluster(review: ReviewedToken) -> Arc<Cluster> {
    let pod = Pod {
        uid: "u1".into(),
        labels: [("app.kubernetes.io/instance".to_owned(), "rel".to_owned())].into(),
        image_ids: vec!["registry/agent@sha256:good".into()],
        ..Pod::default()
    };
    Arc::new(Cluster { review: Mutex::new(review), pod, reviews: Mutex::new(0) })
}

#[tokio::test(start_paused = true)]
async fn a_pod_proves_itself_with_its_service_account_token() {
    let api = cluster(review());
    let pods = Arc::new(PodVerifier::new(api.clone(), "carrier", &[" sha256:good ".into(), String::new()]));
    let check = SenderCheck::new(true, Some(pods.clone()), MAX_AGE, nonces());
    let cnf = object(json!({"kind": "pod", "namespace": "ns", "release": "rel"}));
    for _ in 0..3 {
        assert_eq!(check.check(&cnf, presented(None, Some("sa"))).await.unwrap(), "pod:ns/pod-1");
    }
    assert_eq!(*api.reviews.lock().unwrap(), 1, "asked once in a while");

    // A cached answer is still held against each grant.
    assert_eq!(why(pods.verify("sa", "other", "rel").await), "agent pod is in the wrong namespace");
    for release in ["other", ""] {
        assert!(why(pods.verify("sa", "ns", release).await).contains("not the one carrier created"));
    }
    tokio::time::advance(Duration::from_secs(31)).await;
    pods.verify("sa", "ns", "rel").await.unwrap();
    assert_eq!(*api.reviews.lock().unwrap(), 2);

    let strict = PodVerifier::new(api, "carrier", &["sha256:other".into()]);
    assert!(why(strict.verify("sa", "ns", "rel").await).contains("not allow-listed"));
}

#[tokio::test]
async fn tokens_that_prove_no_pod_are_refused() {
    let without_pod = ReviewedToken { extra: BTreeMap::new(), ..review() };
    let mut replaced = review();
    replaced.extra.insert("authentication.kubernetes.io/pod-uid".into(), vec!["u2".into()]);
    for (review, expected) in [
        (ReviewedToken { authenticated: false, ..review() }, "agent token not authenticated"),
        (ReviewedToken { audiences: vec![], ..review() }, "agent token has the wrong audience"),
        (ReviewedToken { username: "admin".into(), ..review() }, "agent token is not a ServiceAccount token"),
        (without_pod, "agent token is not bound to a pod"),
        (replaced, "agent pod UID does not match its token"),
    ] {
        let pods = PodVerifier::new(cluster(review), "carrier", &[]);
        assert_eq!(why(pods.verify("sa", "ns", "rel").await), expected);
    }
}

#[tokio::test]
async fn asks_the_api_server_as_carriers_own_account() {
    use carrier_net::test_server::TestServer;
    use carrier_net::{HttpClient, HttpOptions};

    let server = TestServer::with(|request| {
        if request.starts_with("POST /apis/authentication.k8s.io/v1/tokenreviews") {
            let status = json!({
                "authenticated": true, "audiences": ["carrier"],
                "user": {"username": "system:serviceaccount:ns:agent", "extra": {"k": ["v"]}},
            });
            return (201, json!({"status": status}));
        }
        if request.starts_with("GET /api/v1/namespaces/ns/pods/pod-1 ") {
            let pod = json!({
                "metadata": {"uid": "u1", "labels": {"a": "b"}},
                "status": {"containerStatuses": [{"imageID": "i@sha256:x"}, {"imageID": ""}]},
            });
            return (200, pod);
        }
        (404, json!({"kind": "Status"}))
    })
    .await;
    let file = std::env::temp_dir().join(format!("carrier-auth-{}", uuid::Uuid::new_v4()));
    std::fs::write(&file, "own-token\n").unwrap();
    let http = HttpClient::trusted(HttpOptions::default()).unwrap();
    let api = KubernetesApi::new(http, server.url(), file.clone());

    let review = api.review_token("sa", "carrier").await.unwrap();
    assert!(review.authenticated);
    assert_eq!(review.extra["k"], ["v"]);
    let pod = api.pod("ns", "pod-1").await.unwrap();
    assert_eq!((pod.uid.as_str(), pod.image_ids), ("u1", vec!["i@sha256:x".to_owned()]));
    assert_eq!(why(api.pod("ns", "gone").await), "agent pod does not exist any more");
    assert!(why(api.pod("ns", "../../secrets/x").await).contains("invalid pod"));
    std::fs::remove_file(file).unwrap();

    let requests = server.requests();
    assert!(requests.iter().all(|r| r.to_lowercase().contains("authorization: bearer own-token")));
    assert!(requests[0].contains(r#""audiences":["carrier"]"#));
    assert_eq!(requests.len(), 3, "an invalid name is not asked for");
}

#[test]
fn the_public_url_is_the_one_the_client_addressed() {
    let url = |headers: &[(&str, &str)]| {
        public_url(
            |name| headers.iter().find(|(n, _)| *n == name).map(|(_, v)| (*v).to_owned()),
            "http",
            "/mcp/proxy/x",
        )
    };
    assert_eq!(url(&[("host", "a:8000")]), "http://a:8000/mcp/proxy/x");
    let forwarded = [("host", "a"), ("x-forwarded-proto", "https, http"), ("x-forwarded-host", "pub.example")];
    assert_eq!(url(&forwarded), "https://pub.example/mcp/proxy/x");
}

#[tokio::test]
async fn a_nonce_is_remembered_for_as_long_as_its_proof_is_fresh() {
    let device = Device::new();
    let request = SignedRequest { token: "grant", method: "POST", url: URL };
    let max_age = Duration::from_secs(60);
    let store = Arc::new(Recorder { answer: Ok(true), calls: Mutex::default() });
    let verifier = ProofVerifier::new(max_age, store.clone());
    // From the fastest clock that is accepted: fresh for twice the allowance.
    let ahead = Utc::now().timestamp() + max_age.as_secs() as i64;
    let proof = device.proof(json!({"iat": ahead, "jti": "n".repeat(100_000)}));
    verifier.verify(&proof, &request, |_| true).await.unwrap();
    let calls = store.calls.lock().unwrap();
    let (key, ttl) = &calls[0];
    // `iat` counts whole seconds.
    assert!(ttl.unwrap() >= max_age * 2 + Duration::from_secs(2), "{ttl:?}");
    assert_eq!(key.len(), 43, "a client cannot make carrier store long keys");
}
