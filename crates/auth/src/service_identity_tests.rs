use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use carrier_net::jws::{self, VerifyingKey};
use carrier_net::test_keys::rsa;
use carrier_net::test_server::TestServer;
use carrier_net::HttpOptions;

const SECOND: Duration = Duration::from_secs(1);

fn identity(name: &str, url: &str) -> IdentityConfig {
    IdentityConfig {
        name: name.into(),
        token_url: format!("{url}/token"),
        client_id: format!("client-{name}"),
        audience: "https://auth.example".into(),
        scopes: "openid urn:scope:x".into(),
        key_id: Some("key-1".into()),
        private_key: Some(rsa().pem.clone()),
    }
}

fn service(identities: Option<Vec<IdentityConfig>>, default: Option<&str>) -> ServiceIdentities {
    let http = HttpClient::trusted(HttpOptions::default()).unwrap();
    ServiceIdentities::new(http, identities, default.map(str::to_owned), vec!["api.example".into()])
}

/// Answers with `token-1`, `token-2`, …
async fn server(expires_in: Value) -> TestServer {
    let count = AtomicUsize::new(0);
    TestServer::with(move |_| {
        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
        (200, json!({"access_token": format!("token-{n}"), "expires_in": expires_in}))
    })
    .await
}

fn why<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

#[tokio::test]
async fn asks_for_a_token_with_a_signed_assertion() {
    let server = server(json!(3600)).await;
    let mut config = identity("default", &server.url());
    // One line with escaped line breaks, as secret stores deliver it.
    config.private_key = Some(rsa().pem.replace('\n', "\\n"));
    let service = service(Some(vec![config]), None);
    assert_eq!(service.token(None, "https://api.example/x").await.unwrap(), "token-1");

    let request = &server.requests()[0];
    assert!(request.starts_with("POST /token "));
    assert!(request.contains("application/x-www-form-urlencoded"));
    let body = request.split("\r\n\r\n").nth(1).unwrap();
    let form: BTreeMap<_, _> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    assert_eq!(form["grant_type"], "urn:ietf:params:oauth:grant-type:jwt-bearer");
    assert_eq!(form["scope"], "openid urn:scope:x");
    let assertion = Jws::parse(&form["assertion"]).unwrap();
    assert_eq!((assertion.header_str("alg"), assertion.header_str("kid")), (Some("RS256"), Some("key-1")));
    let key = VerifyingKey::from_jwk(rsa().jwk("k").as_object().unwrap()).unwrap();
    let claims = assertion.verify(&key).unwrap();
    assert_eq!((&claims["iss"], &claims["sub"]), (&json!("client-default"), &json!("client-default")));
    assert_eq!(claims["aud"], "https://auth.example");
    assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), 300);
}

#[tokio::test]
async fn tokens_are_cached_per_identity_until_shortly_before_they_expire() {
    for (expires_in, requests) in [(json!(3600), 1), (json!(30), 2)] {
        let server = server(expires_in).await;
        let service = service(Some(vec![identity("default", &server.url())]), None);
        service.token_for(None).await.unwrap();
        service.token_for(Some("default")).await.unwrap();
        assert_eq!(server.requests().len(), requests);
    }
    let server = server(json!(3600)).await;
    let service = service(Some(vec![identity("a", &server.url()), identity("b", &server.url())]), None);
    let (first, again) = tokio::join!(service.token_for(Some("a")), service.token_for(Some("a")));
    assert_eq!(first.unwrap(), again.unwrap());
    assert_eq!(server.requests().len(), 1, "concurrent callers share one request");
    service.token_for(Some("b")).await.unwrap();
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn the_lifetime_comes_from_the_answer_or_the_token() {
    let claims = json!({"exp": Utc::now().timestamp() + 900});
    let token = jws::attach(&jws::signing_input(&json!({}), &claims), b"x");
    let of = |expires_in: Value, token: &str| lifetime(json!({"expires_in": expires_in}).as_object().unwrap(), token);
    assert_eq!(of(json!(60), "opaque"), SECOND * 60);
    assert_eq!(of(json!(" 60 "), "opaque"), SECOND * 60);
    let from_token = of(json!(null), &token);
    assert!(from_token > SECOND * 890 && from_token <= SECOND * 900);
    for unusable in [json!(null), json!(0), json!(-5), json!("soon"), json!(true), json!("inf"), json!("NaN")] {
        assert_eq!(of(unusable.clone(), "opaque"), DEFAULT_TTL, "{unusable}");
    }
}

#[tokio::test]
async fn a_token_goes_to_allowed_hosts_only() {
    let server = server(json!(3600)).await;
    let service = service(Some(vec![identity("default", &server.url())]), None);
    for url in ["https://evil.example/", "https://api.example.evil.example/", "not a url"] {
        assert!(matches!(service.token(None, url).await, Err(Error::Forbidden(_))), "{url}");
    }
    assert!(server.requests().is_empty(), "nothing is minted either");
}

#[tokio::test]
async fn an_identity_is_chosen_by_name_default_or_being_the_only_one() {
    let chosen = |names: &[&str], default: Option<&str>, name: Option<&str>| {
        let all = names.iter().map(|n| identity(n, "https://auth.example")).collect();
        service(Some(all), default).describe(name).map(|(i, _)| i.name.clone()).map_err(|e| e.to_string())
    };
    assert_eq!(chosen(&["a", "b"], None, Some("b")).unwrap(), "b");
    assert_eq!(chosen(&["a", "b"], Some("b"), None).unwrap(), "b");
    assert_eq!(chosen(&["a", "default"], None, None).unwrap(), "default");
    assert_eq!(chosen(&["a"], None, None).unwrap(), "a");
    let error = chosen(&["a", "b"], None, None).unwrap_err();
    assert!(error.contains("none is the default — name one of a, b on the call"), "{error}");
    let error = chosen(&["a", "b"], None, Some("c")).unwrap_err();
    assert!(error.contains("No service identity named 'c' is configured — available: a, b"), "{error}");
    assert!(chosen(&[], None, None).unwrap_err().contains("no identity is configured"));
}

#[tokio::test]
async fn a_configuration_that_cannot_work_is_named_at_startup() {
    let off = service(None, None);
    off.validate().unwrap();
    assert!(why(off.token_for(None).await).contains("SERVICE_AUTH_ENABLED=true"));
    assert!(why(service(Some(vec![]), None).validate()).contains("SERVICE_AUTH_IDENTITIES"));

    let half = IdentityConfig { audience: String::new(), private_key: None, ..identity("default", "https://a") };
    let named = IdentityConfig { client_id: String::new(), ..identity("crm", "https://a") };
    let service = service(Some(vec![half, named]), None);
    let error = why(service.validate());
    assert!(error.contains("audience (SERVICE_AUTH_AUDIENCE), private_key (SERVICE_AUTH_PRIVATE_KEY)"), "{error}");
    assert!(error.contains("Service identity 'crm' is incomplete — missing: client_id"), "{error}");
    assert!(why(service.token_for(None).await).contains("is incomplete"));
    assert!(service.describe(Some("crm")).unwrap().1.is_some());
}

#[tokio::test]
async fn failures_say_what_to_do_and_never_show_the_key() {
    let bad_key = IdentityConfig { private_key: Some("hunter2".into()), ..identity("default", "https://a") };
    assert!(!format!("{bad_key:?}").contains("hunter2"));
    let error = why(service(Some(vec![bad_key]), None).token_for(None).await);
    assert!(error.contains("private_key (SERVICE_AUTH_PRIVATE_KEY) holds a valid PEM RSA private key"), "{error}");
    assert!(!error.contains("hunter2"));

    for (status, answer, expected) in [
        (400, json!({"error": "invalid_grant"}), "(status=400): {\"error\":\"invalid_grant\"}"),
        (200, json!([1]), "returned a non-JSON response"),
        (200, json!({}), "returned no access_token"),
        (200, json!({"access_token": 5}), "returned no access_token"),
    ] {
        let server = TestServer::status(status, answer).await;
        let error = why(service(Some(vec![identity("default", &server.url())]), None).token_for(None).await);
        assert!(error.contains(expected), "{error} / {expected}");
    }
}
