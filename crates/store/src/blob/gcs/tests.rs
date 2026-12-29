use std::collections::VecDeque;
use std::sync::Mutex;

use carrier_core::json;
use carrier_net::gcp::ServiceAccountSigner;
use carrier_net::HttpOptions;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;

struct FixedToken;

#[async_trait]
impl AccessTokens for FixedToken {
    async fn token(&self, scopes: &[&str]) -> Result<String> {
        assert_eq!(scopes, [SCOPE]);
        Ok("t0ken".into())
    }
}

/// Answers in the given order; panics when asked more often.
struct Script(Mutex<VecDeque<ResponseTemplate>>);

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().pop_front().expect("no answer left in the script")
    }
}

fn script(answers: impl IntoIterator<Item = ResponseTemplate>) -> Script {
    Script(Mutex::new(answers.into_iter().collect()))
}

fn status(code: u16) -> ResponseTemplate {
    ResponseTemplate::new(code)
}

/// Google has stored the first `count` bytes.
fn stored(count: usize) -> ResponseTemplate {
    match count {
        0 => status(308),
        count => status(308).insert_header("Range", format!("bytes=0-{}", count - 1)),
    }
}

fn store(server: &MockServer) -> GcsBlobStore {
    let http = HttpClient::trusted(HttpOptions::default()).unwrap();
    let config = GcsConfig { endpoint: server.uri(), ..GcsConfig::new("bkt", "/data/") };
    let store = GcsBlobStore::new(http, Arc::new(FixedToken), config).unwrap();
    GcsBlobStore { part_bytes: 4, backoff: Duration::ZERO, ..store }
}

fn content(chunks: &[&str]) -> ByteStream {
    stream::iter(chunks.iter().map(|c| Ok(c.as_bytes().to_vec())).collect::<Vec<_>>()).boxed()
}

/// `(Content-Range, body)` of every request to the upload session.
async fn parts(server: &MockServer) -> Vec<(String, String)> {
    let requests = server.received_requests().await.unwrap();
    let puts = requests.into_iter().filter(|r| r.method.as_str() == "PUT");
    puts.map(|r| {
        assert_eq!(r.headers["authorization"], "Bearer t0ken");
        (r.headers["content-range"].to_str().unwrap().to_owned(), String::from_utf8(r.body).unwrap())
    })
    .collect()
}

async fn resumable(server: &MockServer, answers: impl IntoIterator<Item = ResponseTemplate>) {
    let session = format!("{}/session", server.uri());
    Mock::given(method("POST"))
        .and(path("/upload/storage/v1/b/bkt/o"))
        .and(query_param("uploadType", "resumable"))
        .and(query_param("name", "data/big"))
        .respond_with(status(200).insert_header("Location", session.as_str()))
        .mount(server)
        .await;
    Mock::given(method("PUT")).and(path("/session")).respond_with(script(answers)).mount(server).await;
}

#[tokio::test]
async fn a_small_object_is_one_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/upload/storage/v1/b/bkt/o"))
        .and(query_param("uploadType", "media"))
        .and(query_param("name", "data/runs/r/a.md"))
        .respond_with(script([status(503), status(200)]))
        .expect(2)
        .mount(&server)
        .await;
    let written = store(&server).write("runs/r/a.md", content(&["ab", "cd"])).await.unwrap();
    assert_eq!(written, ("gs://bkt/data/runs/r/a.md".to_owned(), 4));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        (requests[1].body.as_slice(), &requests[1].headers["authorization"]),
        (&b"abcd"[..], &"Bearer t0ken".parse().unwrap())
    );
}

/// Google answers 411 to an upload without a length, and an empty body gets none by itself.
#[tokio::test]
async fn an_empty_object_is_sent_with_its_length() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/upload/storage/v1/b/bkt/o"))
        .and(query_param("uploadType", "media"))
        .and(header("content-length", "0"))
        .respond_with(status(200))
        .expect(1)
        .mount(&server)
        .await;
    let written = store(&server).write("runs/r/none.jsonl", content(&[])).await.unwrap();
    assert_eq!(written, ("gs://bkt/data/runs/r/none.jsonl".to_owned(), 0));
}

#[tokio::test]
async fn a_large_object_is_uploaded_in_parts() {
    let server = MockServer::start().await;
    resumable(&server, [stored(4), stored(8), status(200)]).await;
    let written = store(&server).write("big", content(&["abcdef", "gh", "ij"])).await.unwrap();
    assert_eq!(written, ("gs://bkt/data/big".to_owned(), 10));
    let expected = [("bytes 0-3/*", "abcd"), ("bytes 4-7/*", "efgh"), ("bytes 8-9/10", "ij")];
    assert_eq!(parts(&server).await, expected.map(|(range, body)| (range.to_owned(), body.to_owned())));
}

#[tokio::test]
async fn an_interrupted_upload_continues_from_what_was_stored() {
    let server = MockServer::start().await;
    let answers = [
        stored(2),   // only half of the first part was kept
        stored(4),   // the rest of it
        status(503), // the last part fails,
        stored(4),   // nothing of it was stored,
        status(500), // it fails again,
        status(200), // though this time it had arrived
    ];
    resumable(&server, answers).await;
    assert_eq!(store(&server).write("big", content(&["abcdef"])).await.unwrap().1, 6);
    let expected = [
        ("bytes 0-3/*", "abcd"),
        ("bytes 2-3/*", "cd"),
        ("bytes 4-5/6", "ef"),
        ("bytes */6", ""),
        ("bytes 4-5/6", "ef"),
        ("bytes */6", ""),
    ];
    assert_eq!(parts(&server).await, expected.map(|(range, body)| (range.to_owned(), body.to_owned())));
}

#[tokio::test]
async fn an_upload_that_cannot_finish_fails() {
    let server = MockServer::start().await;
    resumable(&server, (0..2 * MAX_ATTEMPTS).map(|_| status(503))).await;
    let error = store(&server).write("big", content(&["abcdef"])).await.unwrap_err();
    assert_eq!(error, Error::Unavailable("cannot write 'big': the upload makes no progress".into()));

    let server = MockServer::start().await;
    let refused = json!({"error": {"message": "session expired"}});
    resumable(&server, [status(410).set_body_json(refused)]).await;
    let error = store(&server).write("big", content(&["abcdef"])).await.unwrap_err();
    assert_eq!(error, Error::Upstream("cannot write 'big' in bucket 'bkt': HTTP 410: session expired".into()));
}

#[tokio::test]
async fn reads_an_object_or_says_it_is_gone() {
    let server = MockServer::start().await;
    Mock::given(path("/storage/v1/b/bkt/o/data%2Fruns%2Fr%2Fa%2Emd"))
        .and(query_param("alt", "media"))
        .respond_with(status(200).set_body_string("hello"))
        .mount(&server)
        .await;
    let store = store(&server);
    let read: Vec<u8> = store.read("runs/r/a.md").await.unwrap().try_concat().await.unwrap();
    assert_eq!(read, b"hello");
    let error = store.read("runs/r/b.md").await.map(drop).unwrap_err();
    assert_eq!(error, gone("runs/r/b.md"));
}

async fn two_pages(server: &MockServer) {
    let item = |name: &str, updated: &str| json!({"name": name, "size": "5", "updated": updated});
    let first = json!({"items": [item("data/ds_1", "2026-01-01T00:00:00Z")], "nextPageToken": "more"});
    let second = json!({"items": [
        item("data/ds_2", "2026-01-02T00:00:00.5Z"), item("data/ds_3", "2026-01-03T00:00:00Z"),
    ]});
    let list = || Mock::given(method("GET")).and(path("/storage/v1/b/bkt/o")).and(query_param("prefix", "data/ds_"));
    let second = list().and(query_param("pageToken", "more")).respond_with(status(200).set_body_json(second));
    second.with_priority(1).mount(server).await;
    list().respond_with(status(200).set_body_json(first)).mount(server).await;
}

#[tokio::test]
async fn lists_every_page_without_the_own_prefix() {
    let server = MockServer::start().await;
    two_pages(&server).await;
    let expected = ["ds_1", "ds_2", "ds_3"].map(|key| (key.to_owned(), 5));
    assert_eq!(store(&server).list("ds_").await.unwrap(), expected);
}

#[tokio::test]
async fn deletes_old_objects_and_accepts_that_one_is_gone() {
    let server = MockServer::start().await;
    two_pages(&server).await;
    let delete = |name: &str, code| {
        Mock::given(method("DELETE"))
            .and(path(format!("/storage/v1/b/bkt/o/data%2Fds%5F{name}")))
            .respond_with(status(code))
    };
    delete("1", 204).expect(1).mount(&server).await;
    delete("2", 404).expect(1).mount(&server).await;
    let before = "2026-01-02T12:00:00Z".parse().unwrap();
    assert_eq!(store(&server).delete_older("ds_", before).await.unwrap(), 1);
}

/// `ds_1` to `ds_4`, all old, in the states a pin can have.
#[tokio::test]
async fn deletes_no_pinned_object() {
    let server = MockServer::start().await;
    let item = |name: &str, metadata: serde_json::Value| {
        json!({"name": format!("data/ds_{name}"), "size": "5", "updated": "2026-01-01T00:00:00Z",
               "generation": "7", "metageneration": "2", "metadata": metadata})
    };
    let items = json!({"items": [
        item("1", json!({"other": "x"})), item("2", json!({"carrier-pinned": "2999-01-01T00:00:00Z"})),
        item("3", json!({"carrier-pinned": "2026-01-02T00:00:00Z"})), item("4", json!({"carrier-pinned": "1760000000"})),
        item("5", json!({"carrier-pinned": ""})),
    ]});
    Mock::given(method("GET")).respond_with(status(200).set_body_json(items)).mount(&server).await;
    let condition = || Mock::given(method("DELETE")).and(query_param("ifGenerationMatch", "7"));
    let condition = || condition().and(query_param("ifMetagenerationMatch", "2"));
    let changed = condition().and(path("/storage/v1/b/bkt/o/data%2Fds%5F1")).respond_with(status(412));
    changed.with_priority(1).expect(2).mount(&server).await;
    condition().respond_with(status(204)).mount(&server).await;
    let deleted = async || {
        let requests = server.received_requests().await.unwrap();
        let mut deleted: Vec<_> = requests.iter().filter(|r| r.method.as_str() == "DELETE").collect();
        deleted.sort_by_key(|r| r.url.path().to_owned());
        deleted.iter().map(|r| r.url.path().chars().last().unwrap()).collect::<String>()
    };
    let before = "2026-06-01T00:00:00Z".parse().unwrap();
    assert_eq!(store(&server).delete_older("ds_", before).await.unwrap(), 2, "ds_1 was pinned meanwhile");
    assert_eq!(deleted().await, "135");
    let short = store(&server).with_open_pins_kept_for(Duration::from_secs(3600));
    assert_eq!(short.delete_older("ds_", before).await.unwrap(), 3);
    assert_eq!(deleted().await, "1133455");
}

#[tokio::test]
async fn pins_are_kept_in_the_metadata() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/storage/v1/b/bkt/o/data%2Fds%5F1"))
        .respond_with(status(200).set_body_json(json!({"name": "data/ds_1"})))
        .expect(2)
        .mount(&server)
        .await;
    let store = store(&server);
    store.pin("ds_1", "2999-01-01T00:00:00Z".parse().unwrap()).await.unwrap();
    store.pin("ds_1", Utc::now()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<serde_json::Value> = requests.iter().map(|r| r.body_json().unwrap()).collect();
    assert_eq!(bodies[0], json!({"metadata": {"carrier-pinned": "2999-01-01T00:00:00.000000Z"}}));
    assert_eq!(bodies[1], json!({"metadata": {"carrier-pinned": null}}));
    assert_eq!(store.pin("ds_2", Utc::now()).await, Err(gone("ds_2")));
}

struct Signer;

#[async_trait]
impl ServiceAccountSigner for Signer {
    async fn email(&self) -> Result<String> {
        Ok("sa@p.iam".into())
    }

    async fn sign(&self, _: &[u8]) -> Result<Vec<u8>> {
        Ok(vec![0xab])
    }
}

#[tokio::test]
async fn signed_urls_need_a_signer() {
    let server = MockServer::start().await;
    let ttl = Duration::from_secs(900);
    let store = store(&server);
    assert_eq!(store.signed_url("a/b.gz", SignedMethod::Put, ttl, None).await.unwrap(), None);
    let store = store.with_url_signer(GcsUrlSigner::new(Arc::new(Signer)));
    let url = store.signed_url("a/b.gz", SignedMethod::Put, ttl, Some("application/gzip")).await.unwrap().unwrap();
    assert!(url.starts_with("https://storage.googleapis.com/bkt/data/a/b.gz?"), "{url}");
    assert!(url.contains("X-Goog-SignedHeaders=content-type%3Bhost") && url.ends_with("=ab"), "{url}");
    let url = store.signed_download_url("a/b.gz", "my \"b\".gz", "application/gzip", ttl).await.unwrap().unwrap();
    let named = "response-content-disposition=attachment%3B%20filename%3D%22my%20_b_.gz%22";
    assert!(url.contains(named) && url.contains("response-content-type=application%2Fgzip"), "{url}");
    assert!(matches!(store.signed_url("../b", SignedMethod::Get, ttl, None).await, Err(Error::Invalid(_))));
    assert!(matches!(store.signed_download_url("../b", "b", "a/b", ttl).await, Err(Error::Invalid(_))));
}

#[tokio::test]
async fn a_misconfigured_bucket_is_reported_at_startup() {
    let server = MockServer::start().await;
    let denied = json!({"error": {"message": "carrier@x does not have storage.objects.list access"}});
    Mock::given(method("GET")).respond_with(status(403).set_body_json(denied)).expect(1).mount(&server).await;
    let error = store(&server).check_ready().await.unwrap_err().to_string();
    assert!(error.contains("'bkt'") && error.contains("HTTP 403") && error.contains("objectAdmin"), "{error}");
    let http = HttpClient::trusted(HttpOptions::default()).unwrap();
    assert!(GcsBlobStore::new(http, Arc::new(FixedToken), GcsConfig::new("", "")).is_err());
}
