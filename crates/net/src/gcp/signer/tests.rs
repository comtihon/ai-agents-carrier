use std::path::Path;

use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::{jws, test_keys, HttpOptions};

struct FixedToken;

#[async_trait]
impl AccessTokens for FixedToken {
    async fn token(&self, scopes: &[&str]) -> Result<String> {
        assert_eq!(scopes, [CLOUD_PLATFORM]);
        Ok("t0ken".into())
    }
}

fn http() -> HttpClient {
    HttpClient::trusted(HttpOptions::default()).unwrap()
}

fn adc(credentials_file: Option<&Path>, metadata_url: &str) -> AdcConfig {
    AdcConfig {
        credentials_file: credentials_file.map(Path::to_owned),
        user_credentials_file: Some("does/not/exist.json".into()),
        metadata_url: metadata_url.into(),
    }
}

async fn signer_of(content: &Value) -> Result<Option<Arc<dyn ServiceAccountSigner>>> {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("credentials.json");
    std::fs::write(&file, content.to_string()).unwrap();
    service_account_signer(http(), Arc::new(FixedToken), &adc(Some(&file), "http://unused")).await
}

#[tokio::test]
async fn a_service_account_file_signs_locally() {
    let file = json!({"type": "service_account", "client_email": "sa@p.iam", "private_key": test_keys::rsa().pem});
    let signer = signer_of(&file).await.unwrap().unwrap();
    assert_eq!(signer.email().await.unwrap(), "sa@p.iam");
    let signature = signer.sign(b"message").await.unwrap();
    let jwk = test_keys::rsa().jwk("k");
    let part = |name: &str| jws::decode(jwk[name].as_str().unwrap()).unwrap();
    let public = RsaPublicKeyComponents { n: part("n"), e: part("e") };
    public.verify(&RSA_PKCS1_2048_8192_SHA256, b"message", &signature).unwrap();
    assert!(public.verify(&RSA_PKCS1_2048_8192_SHA256, b"other", &signature).is_err());
}

#[tokio::test]
async fn a_person_cannot_sign_and_a_broken_file_is_not_quoted() {
    let person = json!({"type": "authorized_user", "client_id": "c", "client_secret": "s", "refresh_token": "x"});
    assert!(signer_of(&person).await.unwrap().is_none());
    for file in [
        json!({"type": "service_account", "client_email": "sa@p.iam", "private_key": "do-not-quote"}),
        json!({"type": "service_account", "private_key": "do-not-quote"}),
        json!({"type": 5, "private_key": "do-not-quote"}),
    ] {
        let error = signer_of(&file).await.map(drop).unwrap_err().to_string();
        assert!(error.contains("credentials.json") && !error.contains("do-not-quote"), "{error}");
    }
}

async fn metadata_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/computeMetadata/v1/instance/service-accounts/default/email"))
        .and(header("Metadata-Flavor", "Google"))
        .respond_with(ResponseTemplate::new(200).set_body_string("sa@p.iam\n"))
        .expect(1)
        .mount(&server)
        .await;
    server
}

fn iam(server: &MockServer) -> IamSigner {
    IamSigner { iam_url: server.uri(), ..IamSigner::new(http(), Arc::new(FixedToken), &server.uri()) }
}

#[tokio::test]
async fn without_a_key_iam_signs() {
    let server = metadata_server().await;
    Mock::given(method("POST"))
        .and(path("/projects/-/serviceAccounts/sa@p.iam:signBlob"))
        .and(header("Authorization", "Bearer t0ken"))
        .and(body_json(json!({"payload": STANDARD.encode("message")})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"keyId": "k", "signedBlob": STANDARD.encode("signature")})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let signer = iam(&server);
    for _ in 0..2 {
        assert_eq!(signer.sign(b"message").await.unwrap(), b"signature");
    }
    let found = service_account_signer(http(), Arc::new(FixedToken), &adc(None, &server.uri())).await.unwrap();
    assert!(found.is_some(), "nothing is contacted until something is signed");
}

#[tokio::test]
async fn a_refusal_names_the_missing_role() {
    for (status, transient) in [(403, false), (503, true)] {
        let server = metadata_server().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(status)).mount(&server).await;
        let error = iam(&server).sign(b"message").await.unwrap_err();
        assert_eq!(error.is_transient(), transient);
        let error = error.to_string();
        assert!(error.contains(&format!("HTTP {status}")) && error.contains("serviceAccountTokenCreator"), "{error}");
    }
}
