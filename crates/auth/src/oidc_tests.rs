use std::sync::Mutex;

use super::*;
use crate::testing::skip;
use carrier_core::json;
use carrier_net::jws::RsaSigner;
use carrier_net::test_keys::rsa;
use carrier_net::test_server::TestServer;
use carrier_net::HttpOptions;

/// An identity provider: its key set and what userinfo answers.
struct Provider {
    server: TestServer,
    keys: Arc<Mutex<(u16, Value)>>,
}

impl Provider {
    async fn new(userinfo: (u16, Value)) -> Self {
        let keys = Arc::new(Mutex::new((200, json!({"keys": [rsa().jwk("k1")]}))));
        let current = Arc::clone(&keys);
        let server = TestServer::with(move |request| {
            let path = request.split(' ').nth(1).unwrap_or_default();
            match path {
                "/keys" => current.lock().unwrap().clone(),
                "/oidc/v1/userinfo" => userinfo.clone(),
                "/.well-known/openid-configuration" => {
                    let host = request.lines().find_map(|l| l.to_lowercase().strip_prefix("host: ").map(str::to_owned));
                    (200, json!({"jwks_uri": format!("http://{}/keys", host.unwrap())}))
                }
                _ => (404, json!({})),
            }
        })
        .await;
        Self { server, keys }
    }

    fn config(&self) -> OidcConfig {
        OidcConfig {
            issuer: Some(self.server.url()),
            jwks_url: Some(format!("{}/keys", self.server.url())),
            audience: vec!["https://carrier.example , 315,".into()],
            ..OidcConfig::default()
        }
    }

    fn validator(&self, config: OidcConfig) -> TokenValidator {
        TokenValidator::new(HttpClient::trusted(HttpOptions::default()).unwrap(), config).unwrap()
    }

    fn asked(&self, path: &str) -> usize {
        self.server.requests().iter().filter(|r| r.contains(&format!(" {path} "))).count()
    }

    fn token(&self, kid: Value, changes: Value) -> String {
        let mut claims = json!({
            "sub": "u1", "iss": self.server.url(), "aud": ["client", "315"], "exp": Utc::now().timestamp() + 300,
        });
        for (name, value) in changes.as_object().unwrap() {
            match value {
                Value::Null => claims.as_object_mut().unwrap().remove(name),
                value => claims.as_object_mut().unwrap().insert(name.clone(), value.clone()),
            };
        }
        let header = json!({"kid": kid}).as_object().unwrap().clone();
        RsaSigner::from_pem(&rsa().pem).unwrap().sign(header, &claims).unwrap()
    }
}

fn why<T: std::fmt::Debug>(result: Result<T>) -> String {
    match result {
        Err(Error::Unauthorized(why)) => why,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_token_of_the_provider_is_accepted_and_its_keys_are_fetched_once() {
    let provider = Provider::new((500, json!({}))).await;
    let tokens = provider.validator(provider.config());
    for aud in [json!(["client", "315"]), json!("https://carrier.example")] {
        let claims = tokens.validate(&provider.token(json!("k1"), json!({"aud": aud}))).await.unwrap();
        assert_eq!(claims["sub"], "u1");
    }
    assert_eq!(provider.asked("/keys"), 1);
    assert_eq!(provider.asked("/oidc/v1/userinfo"), 0);
}

#[tokio::test]
async fn invalid_tokens_are_refused_with_the_reason() {
    let provider = Provider::new((401, json!({}))).await;
    let tokens = provider.validator(provider.config());
    let now = Utc::now().timestamp();
    let k1 = |changes: Value| provider.token(json!("k1"), changes);
    let good = k1(json!({}));
    let (signed, signature) = good.rsplit_once('.').unwrap();
    let (header, _) = signed.split_once('.').unwrap();
    let forged = jws::encode(json!({"sub": "admin", "exp": now + 300}).to_string());
    let hmac = {
        // The public key as a shared secret.
        let input = jws::signing_input(&json!({"alg": "HS256", "kid": "k1"}), &json!({"sub": "admin"}));
        jws::attach(&input, &jws::hmac_sha256(rsa().pem.as_bytes(), input.as_bytes()))
    };
    let unsigned = jws::signing_input(&json!({"alg": "none", "kid": "k1"}), &json!({"sub": "admin"}));
    for (token, expected) in [
        (k1(json!({"exp": now - 1})), "Token has expired"),
        (k1(json!({"exp": null})), "missing the \"exp\" claim"),
        (k1(json!({"exp": "never"})), "missing the \"exp\" claim"),
        (k1(json!({"nbf": now + 3600})), "not yet valid"),
        (k1(json!({"iss": "https://evil.example"})), "Invalid issuer"),
        (k1(json!({"iss": null})), "Invalid issuer"),
        (k1(json!({"aud": ["client", "999"]})), "Audience doesn't match"),
        (k1(json!({"aud": null})), "Audience doesn't match"),
        (format!("{header}.{forged}.{signature}"), "Signature verification failed"),
        (hmac, "alg value is not allowed"),
        (format!("{unsigned}."), "alg value is not allowed"),
        (provider.token(json!(null), json!({})), "KID not found in token header"),
        (provider.token(json!("k9"), json!({})), "No matching key found for KID: k9"),
        ("plain-junk".into(), "Token rejected by userinfo endpoint"),
    ] {
        let error = why(tokens.validate(&token).await);
        assert!(error.contains(expected), "{error} / {expected}");
    }
    tokens.validate(&k1(json!({"nbf": now + 10}))).await.unwrap();
}

#[tokio::test]
async fn unsendable_tokens_are_refused_without_asking_anyone() {
    let provider = Provider::new((200, json!({"sub": "x"}))).await;
    let tokens = provider.validator(provider.config());
    for token in ["", " ", "   ", "\u{ff}\u{fe}junk", "a.b\u{ff}.c", "a\nb"] {
        assert!(why(tokens.validate(token).await).starts_with("Invalid token: "), "{token:?}");
    }
    assert!(provider.server.requests().is_empty());
}

#[tokio::test]
async fn keys_rotate_and_unknown_key_ids_do_not_cause_a_fetch_each() {
    let provider = Provider::new((500, json!({}))).await;
    let tokens = provider.validator(provider.config());
    let (old, new) = (provider.token(json!("k1"), json!({})), provider.token(json!("k2"), json!({})));
    tokens.validate(&old).await.unwrap();
    *provider.keys.lock().unwrap() = (200, json!({"keys": [rsa().jwk("k2"), {"kid": "x", "kty": "OKP"}]}));
    for _ in 0..3 {
        why(tokens.validate(&new).await);
    }
    assert_eq!(provider.asked("/keys"), 1);
    skip(REFETCH_AFTER).await;
    tokens.validate(&new).await.unwrap();
    assert_eq!(provider.asked("/keys"), 2);
    assert!(why(tokens.validate(&old).await).contains("No matching key"), "a withdrawn key is void");
}

#[tokio::test]
async fn a_provider_that_is_down_is_not_the_users_fault() {
    let provider = Provider::new((503, json!({}))).await;
    *provider.keys.lock().unwrap() = (503, json!({}));
    let tokens = provider.validator(provider.config());
    let token = provider.token(json!("k1"), json!({"exp": Utc::now().timestamp() + 999_999}));
    for _ in 0..2 {
        assert!(matches!(tokens.validate(&token).await, Err(Error::Unavailable(_))));
    }
    assert!(matches!(tokens.validate("opaque").await, Err(Error::Unavailable(m)) if m.ends_with("503")));

    // Known keys outlive an outage.
    *provider.keys.lock().unwrap() = (200, json!({"keys": [rsa().jwk("k1")]}));
    skip(REFETCH_AFTER).await;
    tokens.validate(&token).await.unwrap();
    *provider.keys.lock().unwrap() = (503, json!({}));
    skip(KEYS_TTL).await;
    tokens.validate(&token).await.unwrap();
}

#[tokio::test]
async fn an_opaque_token_is_checked_with_userinfo_and_remembered() {
    let provider = Provider::new((200, json!({"sub": "u2"}))).await;
    let tokens = provider.validator(provider.config());
    for _ in 0..2 {
        assert_eq!(tokens.validate("opaque").await.unwrap()["sub"], "u2");
    }
    assert_eq!(provider.asked("/oidc/v1/userinfo"), 1);
    let config = OidcConfig { issuer: None, ..provider.config() };
    assert!(why(provider.validator(config).validate("opaque").await).contains("issuer not set"));
}

#[tokio::test]
async fn userinfo_only_adds_claims() {
    let info = json!({"sub": "u1", "groups": ["g"], "email": "new@x", "aud": "y", "scope": "admin"});
    let provider = Provider::new((200, info)).await;
    let tokens = provider.validator(OidcConfig { enrich: true, ..provider.config() });
    let token = provider.token(json!("k1"), json!({"email": "own@x"}));
    let claims = tokens.validate(&token).await.unwrap();
    assert_eq!((&claims["groups"], &claims["email"]), (&json!(["g"]), &json!("own@x")));
    assert_eq!(claims["aud"], json!(["client", "315"]));
    assert!(!claims.contains_key("scope"));

    for answer in [(200, json!({"sub": "someone-else", "groups": ["g"]})), (500, json!({}))] {
        let provider = Provider::new(answer).await;
        let tokens = provider.validator(OidcConfig { enrich: true, ..provider.config() });
        let claims = tokens.validate(&provider.token(json!("k1"), json!({}))).await.unwrap();
        assert!(!claims.contains_key("groups"));
    }
}

#[tokio::test]
async fn the_key_set_is_found_through_discovery() {
    let provider = Provider::new((500, json!({}))).await;
    let tokens = provider.validator(OidcConfig { jwks_url: None, ..provider.config() });
    tokens.validate(&provider.token(json!("k1"), json!({}))).await.unwrap();
}

#[test]
fn a_configuration_that_cannot_work_is_refused() {
    let http = || HttpClient::trusted(HttpOptions::default()).unwrap();
    assert!(TokenValidator::new(http(), OidcConfig::default()).is_err());
    for algorithm in ["HS256", "none", "PS256"] {
        let config =
            OidcConfig { issuer: Some("https://x".into()), algorithms: vec![algorithm.into()], ..Default::default() };
        assert!(TokenValidator::new(http(), config).is_err(), "{algorithm}");
    }
}
