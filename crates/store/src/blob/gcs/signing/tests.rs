use async_trait::async_trait;
use serde::Deserialize;

use super::*;

/// Expects one message and answers with a prepared signature.
struct Prepared {
    email: &'static str,
    message: String,
    signature: Vec<u8>,
}

#[async_trait]
impl ServiceAccountSigner for Prepared {
    async fn email(&self) -> Result<String> {
        Ok(self.email.into())
    }

    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        assert_eq!(std::str::from_utf8(message).unwrap(), self.message);
        Ok(self.signature.clone())
    }
}

fn signer(email: &'static str, message: &str, url: &str) -> GcsUrlSigner {
    let (_, signature) = url.rsplit_once("X-Goog-Signature=").unwrap();
    let digit = |at: usize| u8::from_str_radix(&signature[at..at + 2], 16).unwrap();
    let signature = (0..signature.len()).step_by(2).map(digit).collect();
    GcsUrlSigner::new(Arc::new(Prepared { email, message: message.into(), signature }))
}

fn get<'a>(bucket: &'a str, object: &'a str) -> SignRequest<'a> {
    let ttl = Duration::from_secs(900);
    SignRequest { bucket, object, method: SignedMethod::Get, ttl, content_type: None, filename: None }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    description: String,
    bucket: String,
    object: String,
    method: String,
    expiration: u64,
    timestamp: DateTime<Utc>,
    expected_string_to_sign: String,
    expected_url: String,
}

/// Cases of `storage/v1/v4_signatures.json` in googleapis/conformance-tests.
#[tokio::test]
async fn agrees_with_googles_conformance_tests() {
    let cases: Vec<Case> = serde_json::from_str(include_str!("google_v4.json")).unwrap();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let endpoint = case.expected_url.split_once(&format!("/{}", case.bucket)).unwrap().0;
        let email = "test-iam-credentials@dummy-project-id.iam.gserviceaccount.com";
        let signer = signer(email, &case.expected_string_to_sign, &case.expected_url).with_endpoint(endpoint);
        let method = if case.method == "PUT" { SignedMethod::Put } else { SignedMethod::Get };
        let ttl = Duration::from_secs(case.expiration);
        let request = SignRequest { method, ttl, ..get(&case.bucket, &case.object) };
        assert_eq!(signer.sign_at(&request, case.timestamp).await.unwrap(), case.expected_url, "{}", case.description);
    }
}

/// Made with google-cloud-storage for Python (`generate_signed_url_v4`), whose
/// signer answered `01ab736967`.
#[tokio::test]
async fn types_and_file_names_are_signed() {
    let now = "2026-01-02T03:04:05Z".parse().unwrap();
    let query = "X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential=sa%40p.iam.gserviceaccount.com%2F20260102%2Fauto\
                 %2Fstorage%2Fgoog4_request&X-Goog-Date=20260102T030405Z&X-Goog-Expires=900&X-Goog-SignedHeaders=";
    let scope = "GOOG4-RSA-SHA256\n20260102T030405Z\n20260102/auto/storage/goog4_request\n";
    let download = SignRequest {
        content_type: Some("application/x-ndjson"),
        filename: Some("my data (1).jsonl"),
        ..get("bkt", "data/ds_1.jsonl")
    };
    let upload = SignRequest {
        method: SignedMethod::Put,
        content_type: Some("application/gzip"),
        ..get("bkt", "w/r-1/workspace.tar.gz")
    };
    for (request, digest, rest) in [
        (
            download,
            "5fe8edddf02f35778a2fc37393bac871479120142bbe515cd08d532ce9ec70ef",
            "host&response-content-disposition=attachment%3B%20filename%3D%22my%20data%20%281%29.jsonl%22\
             &response-content-type=application%2Fx-ndjson",
        ),
        (upload, "590b1950c49a55232131704028428388f9ca7db9d40debda4ce52b5035e601e1", "content-type%3Bhost"),
    ] {
        let object = request.object;
        let url = format!("https://storage.googleapis.com/bkt/{object}?{query}{rest}&X-Goog-Signature=01ab736967");
        let signer = signer("sa@p.iam.gserviceaccount.com", &format!("{scope}{digest}"), &url);
        assert_eq!(signer.sign_at(&request, now).await.unwrap(), url);
    }
}

#[tokio::test]
async fn refuses_what_google_would() {
    let signer = signer("sa@p.iam", "never signed", "X-Goog-Signature=00");
    let day = Duration::from_secs(24 * 3600);
    for request in [
        SignRequest { ttl: day * 8, ..get("b", "o") },
        SignRequest { ttl: Duration::from_millis(900), ..get("b", "o") },
        SignRequest { content_type: Some("a/b\nhost:evil"), ..get("b", "o") },
        get("", "o"),
        get("b", ""),
    ] {
        assert!(matches!(signer.sign(&request).await, Err(Error::Invalid(_))), "{request:?}");
    }
}

#[test]
fn a_file_name_cannot_leave_its_quotes() {
    assert_eq!(attachment("a\"; x=\"\\\r\n.csv"), "attachment; filename=\"a_; x=____.csv\"");
}
