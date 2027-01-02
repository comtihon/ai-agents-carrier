//! `upload_files` over HTTP: the tool call, then the files from a shell.

use std::cell::RefCell;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_auth::grants::{AgentGrant, GrantAuthority, GrantKey};
use carrier_core::ports::Repository;
use carrier_core::{json, Value};
use carrier_integrations::github::GitHubInstallation;
use carrier_net::test_keys::rsa;
use carrier_server::app::Foundation;
use carrier_store::Store;
use reqwest::multipart::{Form, Part};
use tracing_subscriber::filter::LevelFilter;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::agents::{serve, Served};
use crate::support::Api;

const SIGNING: &str = "unit-test-agent-grant-signing-key-0123456789";
const CONTENT: &[u8] = b"\xff\x00 what-the-file-says \r\n";

thread_local! {
    static LOGGED: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// Keeps what is logged on the threads that ask for it. A test and its server
/// share one.
pub struct Log;

impl Write for Log {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        LOGGED.with_borrow_mut(|logged| logged.as_mut().map(|logged| logged.extend_from_slice(data)));
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// For the whole process: with a subscriber of one thread, `tracing` may
    /// decide on another that nobody listens.
    pub fn start() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let lines = tracing_subscriber::fmt().with_max_level(LevelFilter::TRACE).with_ansi(false);
            tracing::subscriber::set_global_default(lines.with_writer(|| Self).finish()).unwrap();
        });
        LOGGED.set(Some(Vec::new()));
    }

    pub fn text() -> String {
        String::from_utf8(LOGGED.take().unwrap()).unwrap()
    }
}

/// Pull request 7 of acme/api, with a lock file on its branch.
async fn github() -> MockServer {
    let github = MockServer::start().await;
    let repo = json!({ "full_name": "acme/api" });
    let head = json!({ "ref": "update", "sha": "abc123", "repo": repo });
    let pull = json!({ "number": 7, "state": "open", "head": head, "base": { "ref": "staging", "repo": repo } });
    let lock = json!({ "path": "package-lock.json", "mode": "100644", "type": "blob", "sha": "old" });
    for (verb, at, status, answer) in [
        ("GET", "", 200, json!({ "default_branch": "main" })),
        ("GET", "pulls/7", 200, pull),
        ("GET", "branches/update", 200, json!({ "protected": false })),
        ("GET", "git/ref/heads/update", 200, json!({ "object": { "sha": "abc123" } })),
        ("GET", "git/commits/abc123", 200, json!({ "tree": { "sha": "tree" } })),
        ("GET", "git/trees/tree", 200, json!({ "truncated": false, "tree": [lock] })),
        ("POST", "git/blobs", 201, json!({ "sha": "blob" })),
        ("POST", "git/trees", 201, json!({ "sha": "new-tree" })),
        ("POST", "git/commits", 201, json!({ "sha": "new-head" })),
        ("PATCH", "git/refs/heads/update", 200, json!({})),
    ] {
        let answer = ResponseTemplate::new(status).set_body_json(answer);
        let at = format!("/repos/acme/api/{at}");
        let request = Mock::given(method(verb)).and(path(at.trim_end_matches('/')));
        request.respond_with(answer).mount(&github).await;
    }
    let token = json!({ "token": "ghs_unit", "expires_at": "2099-01-01T00:00:00Z" });
    let minting = Mock::given(method("POST")).and(path("/app/installations/42/access_tokens"));
    minting.respond_with(ResponseTemplate::new(201).set_body_json(token)).mount(&github).await;
    github
}

struct Bench {
    carrier: Served,
    http: reqwest::Client,
    grant: String,
}

impl Bench {
    async fn new(github: &MockServer) -> Self {
        let servers = json!([{ "name": "github", "url": "http://127.0.0.1:1/mcp", "auth": "github_app" }]);
        let vars = [
            ("MCP_BROKER_ENABLED", "true"),
            ("AGENT_GRANT_SIGNING_KEY", SIGNING),
            ("MCP_INTEGRATIONS", &servers.to_string()),
            ("GITHUB_APP_ID", "1234"),
            ("GITHUB_APP_SLUG", "carrier-test"),
            ("GITHUB_APP_PRIVATE_KEY", rsa().pem.as_str()),
            ("GITHUB_API_URL", &github.uri()),
        ];
        let foundation = Foundation::memory(&vars).unwrap();
        let installation = json!({ "id": "42", "account": "acme", "repositories": ["acme/api"] });
        let installation: GitHubInstallation = serde_json::from_value(installation).unwrap();
        let installations: Arc<dyn Repository<GitHubInstallation>> = foundation.store.repository();
        installations.put(&installation).await.unwrap();
        let api = Api::from(foundation, carrier_server::plugins::all()).await;
        let carrier = serve(api.app).await;

        let hour = Duration::from_secs(3600);
        let authority = GrantAuthority::new(Some(GrantKey::Hmac(SIGNING.into())), hour, Store::memory().repository());
        let options = json!({ "repositories": ["acme/api"], "permissions": { "contents": "write" } });
        let grant = AgentGrant {
            run_id: "r1".into(),
            mcp: [("github".into(), vec!["upload_files".into()])].into(),
            mcp_opts: [("github".into(), options.as_object().unwrap().clone())].into(),
            ..AgentGrant::default()
        };
        let grant = authority.mint(grant, None).await.unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self { carrier, http, grant }
    }

    /// What the tool answers.
    async fn announce(&self) -> Value {
        let arguments = json!({
            "owner": "acme", "repo": "api", "pullNumber": 7, "head_sha": "abc123", "message": "fix: lock file",
            "files": [{ "path": "package-lock.json" }],
        });
        let call = json!({ "name": "upload_files", "arguments": arguments });
        let message = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": call });
        let request = self.http.post(format!("http://{}/mcp/proxy/github", self.carrier.address));
        let answered = request.bearer_auth(&self.grant).json(&message).send().await.unwrap();
        let answered: Value = answered.json().await.unwrap();
        assert_eq!(answered["result"]["isError"], false, "{answered}");
        serde_json::from_str(answered["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    async fn send(&self, handed: &Value, content: Vec<u8>) -> reqwest::Result<(u16, Value)> {
        let form = Form::new().part("file0", Part::bytes(content).file_name("package-lock.json"));
        let request = self.http.post(handed["upload_url"].as_str().unwrap()).bearer_auth(secret(handed));
        let answered = request.multipart(form).send().await?;
        Ok((answered.status().as_u16(), answered.json().await?))
    }
}

fn secret(handed: &Value) -> &str {
    let (_, rest) = handed["command"].as_str().unwrap().split_once("Bearer ").unwrap();
    rest.split('\'').next().unwrap()
}

async fn sent(github: &MockServer, verb: &str) -> Vec<Value> {
    let all = github.received_requests().await.unwrap();
    let matching = all.iter().filter(|r| r.method.as_str() == verb && r.url.path().starts_with("/repos/"));
    matching.map(|r| serde_json::from_slice(&r.body).unwrap()).collect()
}

#[tokio::test]
async fn files_sent_from_a_shell_are_committed_and_nothing_secret_is_logged() {
    Log::start();
    let github = github().await;
    let bench = Bench::new(&github).await;
    let handed = bench.announce().await;
    let url = handed["upload_url"].as_str().unwrap();
    assert!(url.starts_with(&format!("http://{}/mcp/proxy/github/uploads/", bench.carrier.address)), "{url}");
    assert!(!url.contains(secret(&handed)));

    let get = bench.http.get(url).bearer_auth(secret(&handed)).send().await.unwrap();
    assert_eq!(get.status(), 405);
    let bare = bench.http.post(url).send().await.unwrap();
    assert_eq!(bare.status(), 401);
    let done = bench.send(&handed, CONTENT.to_vec()).await.unwrap();
    assert_eq!(done, (200, json!({ "status": "committed", "head_sha": "new-head" })));
    let again = bench.send(&handed, CONTENT.to_vec()).await.unwrap();
    assert_eq!(again.0, 401);

    let posted = sent(&github, "POST").await;
    let content = STANDARD.encode(CONTENT);
    assert_eq!(posted[0], json!({ "encoding": "base64", "content": content }));
    assert_eq!(posted[2]["parents"], json!(["abc123"]));
    assert_eq!(sent(&github, "PATCH").await, [json!({ "sha": "new-head", "force": false })]);

    let log = Log::text();
    let audited = log.lines().filter(|line| line.contains("broker_audit") && line.contains(r#""kind":"upload""#));
    let outcomes: Vec<bool> = audited.map(|line| line.contains(r#""outcome":"ok""#)).collect();
    assert_eq!(outcomes, [false, true, false], "{log}");
    for hidden in [secret(&handed), "what-the-file-says", &content] {
        assert!(!log.contains(hidden), "{hidden} was logged");
    }
}

#[tokio::test]
async fn an_upload_that_is_too_large_is_cut_off() {
    let github = github().await;
    let bench = Bench::new(&github).await;
    // More than other requests to this path may have, and then too much.
    let handed = bench.announce().await;
    assert_eq!(bench.send(&handed, vec![b'x'; 19 << 20]).await.unwrap().0, 200);
    let handed = bench.announce().await;
    // Refused while it is still being sent, so the client may see only that.
    if let Ok((status, answer)) = bench.send(&handed, vec![b'x'; 21 << 20]).await {
        assert_eq!(status, 413);
        assert!(answer["detail"].as_str().unwrap().contains("20 MiB"), "{answer}");
    }
    assert_eq!(sent(&github, "PATCH").await.len(), 1);
}
