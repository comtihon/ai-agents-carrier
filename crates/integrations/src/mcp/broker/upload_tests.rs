use std::collections::BTreeMap;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use carrier_core::integrations::{McpAuth, McpIntegration};
use carrier_core::ports::KeyValueStore;

use super::tests::{gate, grants, sender};
use super::*;
use crate::github::fixture::{pull, with, Hub, BRANCH_PATH, REPO};
use crate::mcp::tests::{deps, server, FakeServer};
use crate::mcp::{McpServers, McpService};
use crate::testing::{object, MemoryKv};

const FILE: &str = "100644";
/// Neither UTF-8 nor without line ends that could be changed.
const BINARY: &[u8] = b"\xff\x00\r\n\x89";

struct Bench {
    hub: Hub,
    grants: Arc<GrantAuthority>,
    tickets: Arc<MemoryKv>,
}

/// What the agent was handed.
struct Handed {
    answer: Value,
    id: String,
    bearer: String,
}

impl Bench {
    async fn new() -> Self {
        let hub = Hub::start().await;
        let head =
            [("lock.json", FILE, "old"), ("run.sh", "100755", "x"), ("gone", FILE, "x"), ("link", "120000", "x")];
        hub.diverged(&[], &head, &[]);
        hub.api
            .on(&format!("POST {REPO}/git/blobs"), 201, json!({"sha": "blob-0"}))
            .then(&format!("POST {REPO}/git/blobs"), 201, json!({"sha": "blob-1"}))
            .on(&format!("GET {REPO}/git/ref/heads/{BRANCH_PATH}"), 200, json!({"object": {"sha": "abc123"}}));
        Self { hub, grants: grants(), tickets: Arc::default() }
    }

    /// A carrier that was just started.
    fn broker(&self) -> McpBroker {
        let github = |name: &str| McpIntegration { auth: McpAuth::GithubApp, ..server(name, "https://unused.example") };
        let servers = McpServers::new(vec![github("github"), github("other")], deps(Some(&self.hub)));
        McpBroker::new(gate(&self.grants, false), servers, self.tickets.clone(), Duration::ZERO)
    }

    async fn call(&self, changes: Value) -> Value {
        let arguments = json!({
            "owner": "acme", "repo": "api", "pullNumber": 7, "head_sha": "abc123", "message": "fix: lock",
            "files": [{"path": "lock.json"}],
        });
        self.call_tool("upload_files", with(arguments, changes)).await
    }

    async fn call_tool(&self, tool: &str, arguments: Value) -> Value {
        let options = json!({"repositories": ["acme/api"], "permissions": {"contents": "write"}});
        let grant = AgentGrant {
            run_id: "r".into(),
            mcp: [("github".to_owned(), vec![tool.to_owned()])].into(),
            mcp_opts: [("github".to_owned(), object(options))].into(),
            ..AgentGrant::default()
        };
        let bearer = format!("Bearer {}", self.grants.mint(grant, None).await.unwrap());
        let sender = Sender { url: "https://carrier.example/mcp/proxy/github", ..sender(&bearer) };
        let session = self.broker().admit("github", &sender).await.unwrap();
        session.call_tool(tool, object(arguments)).await.unwrap()
    }

    async fn announce(&self, files: Value) -> Handed {
        Self::handed(self.call(json!({ "files": files })).await)
    }

    /// Pull request 7 conflicts in `lock.json` and `a.py`.
    async fn in_conflict() -> Self {
        let bench = Self::new().await;
        let files = |lock, code| [("lock.json", "100755", lock), ("a.py", FILE, code)];
        bench.hub.diverged(&files("1", "1\n"), &files("2", "2\n"), &files("3", "3\n"));
        bench
    }

    async fn merge(&self, files: Value) -> Value {
        let arguments = json!({"owner": "acme", "repo": "api", "pullNumber": 7, "head_sha": "abc123",
                               "base_sha": "tip", "files": files});
        self.call_tool("merge_base_branch", arguments).await
    }

    fn handed(called: Value) -> Handed {
        assert_eq!(called["isError"], false, "{called}");
        let answer: Value = serde_json::from_str(called["content"][0]["text"].as_str().unwrap()).unwrap();
        let id = answer["upload_url"].as_str().unwrap().rsplit('/').next().unwrap().to_owned();
        let command = answer["command"].as_str().unwrap();
        let (_, bearer) = command.split_once("'Authorization: ").unwrap();
        let bearer = bearer.split('\'').next().unwrap().to_owned();
        Handed { answer, id, bearer }
    }

    async fn send(&self, handed: &Handed, parts: &[(&str, &[u8])]) -> Result<Value> {
        self.broker().upload("github", &handed.id, Some(&handed.bearer)).await?.commit(form(parts)).await
    }

    async fn moves(&self) -> Vec<Value> {
        self.hub.api.bodies(&format!("PATCH {REPO}/git/refs/heads/{BRANCH_PATH}")).await
    }
}

fn form(parts: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    parts.iter().map(|(name, content)| ((*name).to_owned(), content.to_vec())).collect()
}

const LOCK: &[(&str, &[u8])] = &[("file0", b"new")];

#[tokio::test]
async fn uploaded_files_become_one_commit_on_the_head() {
    let bench = Bench::new().await;
    let files = json!([{"path": "run.sh"}, {"path": "gone", "delete": true}, {"path": "it's/\"new\".bin"}]);
    let handed = bench.announce(files).await;
    let url = format!("https://carrier.example/mcp/proxy/github/uploads/{}", handed.id);
    assert_eq!(handed.answer["upload_url"], url);
    let command = format!(
        "curl -sS -X POST -H 'Authorization: {}' -F 'file0=@\"run.sh\"' -F 'file2=@\"it'\\''s/\\\"new\\\".bin\"' '{url}'",
        handed.bearer
    );
    assert_eq!(handed.answer["command"], command);
    assert!(bench.hub.writes().await.is_empty());
    let secret = handed.bearer.strip_prefix("Bearer ").unwrap();
    assert_eq!(carrier_net::jws::decode(secret).unwrap().len(), 32);
    let stored = bench.tickets.get("agent_uploads", &handed.id).await.unwrap().unwrap();
    assert!(!stored.to_string().contains(secret), "{stored}");

    let done = bench.send(&handed, &[("file0", b"#!/bin/sh\n"), ("file2", BINARY)]).await.unwrap();
    assert_eq!(done, json!({"status": "committed", "head_sha": "merged"}));
    let bodies = async |what: &str| bench.hub.api.bodies(&format!("POST {REPO}/git/{what}")).await;
    let blob = |content: &[u8]| json!({"encoding": "base64", "content": STANDARD.encode(content)});
    assert_eq!(bodies("blobs").await, [blob(b"#!/bin/sh\n"), blob(BINARY)]);
    let entry = |path: &str, mode: &str, sha: Value| json!({"path": path, "mode": mode, "type": "blob", "sha": sha});
    let tree = json!([
        entry("run.sh", "100755", json!("blob-0")),
        entry("gone", FILE, Value::Null),
        entry("it's/\"new\".bin", FILE, json!("blob-1")),
    ]);
    assert_eq!(bodies("trees").await, [json!({"base_tree": "abc123tree", "tree": tree})]);
    let commit = json!({"message": "fix: lock", "tree": "merged-tree", "parents": ["abc123"]});
    assert_eq!(bodies("commits").await, [commit]);
    assert_eq!(bench.moves().await, [json!({"sha": "merged", "force": false})]);
    let minted = bench.hub.api.bodies("POST /app/installations/42/access_tokens").await;
    assert_eq!(minted.last().unwrap(), &json!({"repositories": ["api"], "permissions": {"contents": "write"}}));

    let again = bench.send(&handed, &[]).await.unwrap_err();
    assert!(matches!(&again, Error::Unauthorized(why) if why.contains("used already")), "{again}");
    assert_eq!(bench.moves().await.len(), 1);
}

#[tokio::test]
async fn a_commit_without_a_change_is_not_made() {
    let bench = Bench::new().await;
    bench.hub.api.on(&format!("POST {REPO}/git/trees"), 201, json!({"sha": "abc123tree"}));
    let handed = bench.announce(json!([{"path": "lock.json"}])).await;
    let answer = bench.send(&handed, LOCK).await.unwrap();
    assert_eq!(answer, json!({"status": "unchanged", "head_sha": "abc123"}));
    assert!(bench.moves().await.is_empty());
}

#[tokio::test]
async fn what_cannot_be_uploaded_is_refused_at_the_call() {
    let one = |path: &str| json!({"files": [{"path": path}]});
    let many: Vec<Value> = (0..101).map(|n| json!({"path": format!("f{n}")})).collect();
    let bench = Bench::new().await;
    for (changes, why) in [
        (one(".github/workflows/ci.yml"), "may not change workflow files"),
        (one("../x"), "not a plain path"),
        (one("link"), "symlink or submodule"),
        (one("link/x"), "link cannot be a file or symlink and a directory"),
        (json!({"files": [{"path": "a"}, {"path": "a/b"}]}), "a cannot be a file or symlink and a directory"),
        (json!({"files": [{"path": "a"}, {"path": "a"}]}), "named twice"),
        (json!({"files": [{"path": "a", "delete": true}]}), "does not exist"),
        (json!({"files": []}), "1 to 100 files"),
        (json!({"files": many}), "1 to 100 files"),
        (json!({"files": [{"path": "a", "content": "x"}]}), "unknown field"),
        (json!({"message": " "}), "message"),
        (json!({"head_sha": "old"}), "the branch is at abc123 now"),
        (json!({"repo": "other"}), "github_repositories"),
    ] {
        let called = bench.call(changes).await;
        let text = called["content"][0]["text"].as_str().unwrap();
        assert!(called["isError"] == true && text.contains(why), "{why}: {text}");
    }
    let head = |changes: Value| {
        let mut pr = pull();
        pr["head"] = with(pr["head"].clone(), changes);
        pr
    };
    for (pr, why) in [
        (head(json!({"repo": {"full_name": "mallory/api"}})), "another repository"),
        (head(json!({"ref": "main"})), "protected"),
        (with(pull(), json!({"state": "closed"})), "is closed"),
    ] {
        bench.hub.pulls(&[pr]);
        let called = bench.call(json!({})).await;
        assert!(called["isError"] == true && called.to_string().contains(why), "{why}: {called}");
    }
    assert!(bench.tickets.keys("agent_uploads").await.unwrap().is_empty());
}

#[tokio::test]
async fn only_the_secret_opens_an_upload_and_a_wrong_one_does_not_use_it_up() {
    let bench = Bench::new().await;
    let handed = bench.announce(json!([{"path": "lock.json"}])).await;
    let other = bench.announce(json!([{"path": "lock.json"}])).await;
    let broker = bench.broker();
    let wrong = format!("{}x", handed.bearer);
    for (server, id, bearer) in [
        ("github", &*handed.id, None),
        ("github", &*handed.id, Some(&*wrong)),
        ("github", &*handed.id, Some(&*other.bearer)),
        ("other", &*handed.id, Some(&*handed.bearer)),
        ("github", "unknown", Some(&*handed.bearer)),
    ] {
        let refused = broker.upload(server, id, bearer).await.err();
        assert!(matches!(refused, Some(Error::Unauthorized(_))), "{server} {id} {bearer:?}: {refused:?}");
    }
    let (one, two) = tokio::join!(
        broker.upload("github", &handed.id, Some(&handed.bearer)),
        broker.upload("github", &handed.id, Some(&handed.bearer))
    );
    assert_eq!(usize::from(one.is_ok()) + usize::from(two.is_ok()), 1);

    tokio::time::pause();
    tokio::time::advance(UPLOAD_WINDOW).await;
    let expired = broker.upload("github", &other.id, Some(&other.bearer)).await.err();
    assert!(matches!(&expired, Some(Error::Unauthorized(why)) if why.contains("expired")), "{expired:?}");
    tokio::time::resume();
    assert!(bench.hub.writes().await.is_empty());
}

#[tokio::test]
async fn exactly_the_named_files_are_taken() {
    let bench = Bench::new().await;
    for (parts, why) in [
        (&[("file0", &b"x"[..]), ("file1", b"y")][..], "not named"),
        (&[("file1", b"y")], "lacks lock.json"),
        (&[], "lacks lock.json"),
    ] {
        let handed = bench.announce(json!([{"path": "lock.json"}])).await;
        let refused = bench.send(&handed, parts).await.unwrap_err();
        assert!(matches!(&refused, Error::Invalid(said) if said.contains(why)), "{why}: {refused}");
    }
    assert!(bench.hub.writes().await.is_empty());
}

#[tokio::test]
async fn a_branch_that_moved_is_left_alone() {
    let bench = Bench::new().await;
    let announce = async || bench.announce(json!([{"path": "lock.json"}])).await;
    let (first, second, third) = (announce().await, announce().await, announce().await);
    // While the commit is made: seen by carrier, then only by GitHub.
    let branch = format!("GET {REPO}/git/ref/heads/{BRANCH_PATH}");
    bench.hub.api.on(&branch, 200, json!({"object": {"sha": "newer"}}));
    let error = bench.send(&first, LOCK).await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("the branch is at newer now")), "{error}");
    assert!(bench.moves().await.is_empty());

    bench.hub.api.on(&branch, 200, json!({"object": {"sha": "abc123"}}));
    let not_forward = json!({"message": "Update is not a fast forward"});
    bench.hub.api.on(&format!("PATCH {REPO}/git/refs/heads/{BRANCH_PATH}"), 422, not_forward);
    let error = bench.send(&second, LOCK).await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("not a fast forward")), "{error}");

    // Before the files arrive.
    let before = bench.hub.writes().await.len();
    bench.hub.head("newer", json!(true));
    let error = bench.send(&third, LOCK).await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("the branch is at newer now")), "{error}");
    assert_eq!(bench.hub.writes().await.len(), before);
}

#[tokio::test]
async fn a_run_that_is_over_pushes_nothing() {
    let bench = Bench::new().await;
    let (waiting, sending) =
        (bench.announce(json!([{"path": "lock.json"}])).await, bench.announce(json!([{"path": "lock.json"}])).await);
    let sending = bench.broker().upload("github", &sending.id, Some(&sending.bearer)).await.unwrap();
    bench.grants.revoke_run("r").await.unwrap();
    for refused in [sending.commit(form(LOCK)).await, bench.send(&waiting, LOCK).await] {
        let error = refused.unwrap_err();
        assert!(matches!(&error, Error::Forbidden(why) if why.contains("is over")), "{error}");
    }
    assert!(bench.moves().await.is_empty());
}

/// `lock.json` is uploaded, `a.py` is an argument.
fn resolved() -> Value {
    json!([{"path": "lock.json", "upload": true}, {"path": "a.py", "content": "23\n"}])
}

#[tokio::test]
async fn a_merge_takes_large_files_from_the_shell() {
    let bench = Bench::in_conflict().await;
    let handed = Bench::handed(bench.merge(resolved()).await);
    assert_eq!(handed.answer["status"], "waiting_for_files");
    let command = handed.answer["command"].as_str().unwrap();
    assert!(command.contains(" -F 'file0=@\"lock.json\"' ") && !command.contains("a.py"), "{command}");
    assert!(bench.hub.writes().await.is_empty());

    let done = bench.send(&handed, &[("file0", BINARY)]).await.unwrap();
    assert_eq!(done, json!({"status": "merged", "head_sha": "merged"}));
    let bodies = async |what: &str| bench.hub.api.bodies(&format!("POST {REPO}/git/{what}")).await;
    assert_eq!(bodies("blobs").await, [json!({"encoding": "base64", "content": STANDARD.encode(BINARY)})]);
    let tree = json!([
        {"path": "a.py", "mode": FILE, "type": "blob", "content": "23\n"},
        {"path": "lock.json", "mode": "100755", "type": "blob", "sha": "blob-0"},
    ]);
    assert_eq!(bodies("trees").await, [json!({"base_tree": "tiptree", "tree": tree})]);
    assert_eq!(bodies("commits").await[0]["parents"], json!(["abc123", "tip"]));
    assert_eq!(bench.moves().await, [json!({"sha": "merged", "force": false})]);
    assert!(matches!(bench.send(&handed, &[("file0", BINARY)]).await, Err(Error::Unauthorized(_))));
}

#[tokio::test]
async fn a_merge_with_open_questions_asks_for_no_upload() {
    let bench = Bench::in_conflict().await;
    let upload = |path: &str| json!([{"path": path, "upload": true}]);
    for (files, why) in [
        (upload("lock.json"), "both sides changed the same lines"),
        (upload("b.py"), "it is not in conflict"),
        (upload("../x"), "not a plain path"),
        (upload(".github/workflows/ci.yml"), "may not change workflow files"),
    ] {
        let called = bench.merge(files).await.to_string();
        assert!(called.contains(why) && !called.contains("waiting_for_files"), "{why}: {called}");
    }
    assert!(bench.tickets.keys("agent_uploads").await.unwrap().is_empty());
}

#[tokio::test]
async fn an_upload_that_does_not_fit_the_merge_commits_nothing() {
    let bench = Bench::in_conflict().await;
    let marked = b"<<<<<<< a\n1\n=======\n2\n>>>>>>> b\n";
    for (parts, why) in [
        (&[][..], "lacks lock.json"),
        (&[("file0", &b"x"[..]), ("file1", b"y")], "not named"),
        (&[("file0", &marked[..])], "conflict markers"),
    ] {
        let handed = Bench::handed(bench.merge(resolved()).await);
        let error = bench.send(&handed, parts).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(said) if said.contains(why)), "{why}: {error}");
    }
    let (late, over) = (Bench::handed(bench.merge(resolved()).await), Bench::handed(bench.merge(resolved()).await));
    let over = bench.broker().upload("github", &over.id, Some(&over.bearer)).await.unwrap();
    bench.hub.head("newer", json!(false));
    let error = bench.send(&late, &[("file0", b"x")]).await.unwrap_err();
    assert!(matches!(&error, Error::Conflict(why) if why.contains("at newer now")), "{error}");
    assert!(bench.hub.writes().await.is_empty());

    bench.hub.head("abc123", json!(false));
    bench.grants.revoke_run("r").await.unwrap();
    let error = over.commit(form(&[("file0", b"x")])).await.unwrap_err();
    assert!(matches!(&error, Error::Forbidden(why) if why.contains("is over")), "{error}");
    assert!(bench.moves().await.is_empty());
}

/// The grant of an agent that only reads: permissions, and no repositories.
#[tokio::test]
async fn a_grant_that_only_reads_mints_no_token_that_writes() {
    let bench = Bench::new().await;
    let fake = FakeServer::start(&["get_file", "push_files"]).await;
    let github = McpIntegration { auth: McpAuth::GithubApp, git_read: true, ..server("github", fake.url()) };
    let servers = McpServers::new(vec![github], deps(Some(&bench.hub)));
    let broker = McpBroker::new(gate(&bench.grants, false), servers, bench.tickets.clone(), Duration::ZERO);
    let options = json!({"permissions": {"contents": "read", "pull_requests": "read"}});
    let grant = AgentGrant {
        mcp: [("github".to_owned(), vec!["*".to_owned()])].into(),
        mcp_opts: [("github".to_owned(), object(options.clone()))].into(),
        ..AgentGrant::default()
    };
    let bearer = format!("Bearer {}", bench.grants.mint(grant, None).await.unwrap());
    let session = broker.admit("github", &sender(&bearer)).await.unwrap();
    let names: Vec<_> = session.list_tools().await.unwrap().iter().map(|tool| tool["name"].clone()).collect();
    assert!(!names.iter().any(|name| name == "upload_files" || name == "merge_base_branch"), "{names:?}");
    // Whether that tool could write is up to the token it is called with.
    session.call_tool("push_files", object(json!({}))).await.unwrap();
    let minted = bench.hub.api.bodies("POST /app/installations/42/access_tokens").await;
    assert!(!minted.is_empty() && minted.iter().all(|body| *body == options), "{minted:?}");
    for tool in ["upload_files", "merge_base_branch"] {
        let arguments = json!({"owner": "acme", "repo": "api", "pullNumber": 7, "head_sha": "abc123", "base_sha": "tip",
                               "message": "fix: lock", "files": [{"path": "lock.json"}]});
        let refused = session.call_tool(tool, object(arguments)).await;
        assert!(refused.is_err() || refused.is_ok_and(|answer| answer["isError"] == true), "{tool}");
    }
    assert!(bench.moves().await.is_empty());
    assert!(broker.git_credentials("github", &sender(&bearer)).await.is_err());
}
