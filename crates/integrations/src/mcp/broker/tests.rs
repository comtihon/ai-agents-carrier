use std::time::Duration;

use carrier_auth::grants::GrantKey;
use carrier_auth::identity::jwk_thumbprint;
use carrier_core::integrations::{McpAuth, McpBroker as McpBrokerMode, McpIntegration};
use carrier_core::model::{WorkflowDefinition, WorkflowRef};
use carrier_core::ports::Repository;
use carrier_core::Object;
use carrier_net::jws;
use chrono::Utc;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

use super::*;
use crate::github::fixture::{Hub, SECOND};
use crate::github::{CheckLogsTool, ResolveTool, UploadTool};
use crate::llm::{LlmApi, LlmClients, LlmCredential, LlmEndpoint};
use crate::mcp::tests::{deps, server, FakeServer};
use crate::mcp::{McpServers, McpService};
use crate::testing::{clients, object, Api, MemoryKv, MemoryRepo, Secrets};

const URL: &str = "https://carrier.example/mcp/proxy/github/git-credentials";

/// A runner's device key.
struct Device(EcdsaKeyPair);

impl Device {
    fn new() -> Self {
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        Self(EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, key.as_ref(), &random).unwrap())
    }

    fn jwk(&self) -> Value {
        let point = self.0.public_key().as_ref();
        json!({"kty": "EC", "crv": "P-256", "x": jws::encode(&point[1..33]), "y": jws::encode(&point[33..])})
    }

    fn cnf(&self) -> Object {
        object(json!({"kind": "runner", "runners": {"r1": jwk_thumbprint(&object(self.jwk())).unwrap()}}))
    }

    fn proof(&self, token: &str) -> String {
        let claims = json!({
            "htm": "POST", "htu": URL, "iat": Utc::now().timestamp(), "jti": uuid::Uuid::new_v4().to_string(),
            "ath": jws::encode(jws::sha256(token)),
        });
        let header = json!({"typ": "carrier-proof+jwt", "alg": "ES256", "jwk": self.jwk()});
        let input = jws::signing_input(&header, &claims);
        jws::attach(&input, self.0.sign(&SystemRandom::new(), input.as_bytes()).unwrap().as_ref())
    }
}

pub(super) fn grants() -> Arc<GrantAuthority> {
    let key = GrantKey::Hmac("grant-signing-secret".into());
    Arc::new(GrantAuthority::new(Some(key), Duration::from_secs(3600), Arc::new(MemoryRepo::default())))
}

pub(super) fn gate(grants: &Arc<GrantAuthority>, required: bool) -> Gate {
    let nonces = Arc::new(MemoryKv::default());
    Gate::new(grants.clone(), Arc::new(SenderCheck::new(required, None, Duration::from_secs(120), nonces)))
}

fn tickets() -> Arc<MemoryKv> {
    Arc::default()
}

pub(super) fn sender(authorization: &str) -> Sender<'_> {
    Sender { method: "POST", url: URL, authorization: Some(authorization), ..Sender::default() }
}

fn status<T>(result: Result<T>) -> u16 {
    match result {
        Ok(_) => 200,
        Err(Error::Unauthorized(message)) => {
            assert_eq!(message, UNAUTHORIZED);
            401
        }
        Err(Error::Forbidden(message)) => {
            assert_eq!(message, FORBIDDEN);
            403
        }
        Err(other) => panic!("{other}"),
    }
}

/// `servers`: name and whether agents reach it through the broker.
fn broker(gate: Gate, servers: &[(&str, bool)], fake: &FakeServer) -> McpBroker {
    let list = servers.iter().map(|(name, brokered)| McpIntegration {
        broker: if *brokered { McpBrokerMode::Proxy } else { McpBrokerMode::Direct },
        ..server(name, fake.url())
    });
    McpBroker::new(gate, McpServers::new(list.collect(), deps(None)), tickets(), Duration::from_secs(60))
}

#[tokio::test]
async fn only_a_grant_for_the_server_opens_the_gate() {
    let fake = FakeServer::start(&["read"]).await;
    let grants = grants();
    let servers = [("tracker", true), ("github", true), ("public", false)];
    let proxy = broker(gate(&grants, false), &servers, &fake);
    let all = vec!["*".to_owned()];
    let mcp = [("tracker", &all), ("public", &all), ("gone", &all)].map(|(n, g)| (n.to_owned(), g.clone()));
    let grant = AgentGrant { run_id: "r".into(), mcp: mcp.into(), ..AgentGrant::default() };
    let token = grants.mint(grant, None).await.unwrap();
    let bearer = format!("Bearer {token}");

    assert_eq!(status(proxy.admit("tracker", &Sender::default()).await), 401);
    assert_eq!(status(proxy.admit("tracker", &sender("Bearer tr-real")).await), 401);
    assert_eq!(status(proxy.admit("tracker", &sender(&format!("{bearer}x"))).await), 401);
    for (server, expected) in [("github", 403), ("public", 403), ("gone", 403), ("tracker", 200)] {
        assert_eq!(status(proxy.admit(server, &sender(&bearer)).await), expected, "{server}");
    }
    let by_key = Sender { api_key: Some(&token), ..Sender::default() };
    assert_eq!(status(proxy.admit("tracker", &by_key).await), 200);

    let strict = broker(gate(&grants, true), &servers, &fake);
    assert_eq!(status(strict.admit("tracker", &sender(&bearer)).await), 403, "the grant is bound to nobody");
    grants.revoke_run("r").await.unwrap();
    assert_eq!(status(proxy.admit("tracker", &sender(&bearer)).await), 401);
}

#[tokio::test]
async fn agents_see_and_call_only_granted_tools() {
    let hub = Hub::start().await;
    let fake = FakeServer::start(&["get_file", "push_files", "create_pull_request", "get_secret"]).await;
    let grants = grants();
    let github = McpIntegration {
        auth: McpAuth::GithubApp,
        allowed_tools: Some(vec!["get_*".into(), "create_pull_request".into()]),
        ..server("github", fake.url())
    };
    let servers = McpServers::new(vec![github], deps(Some(&hub)));
    let proxy = McpBroker::new(gate(&grants, false), servers, tickets(), Duration::from_secs(60));
    let grant = AgentGrant {
        mcp: [("github".to_owned(), vec!["*".to_owned()])].into(),
        mcp_layers: [("github".to_owned(), vec![vec!["*_file*".to_owned(), "create_*".to_owned()]])].into(),
        mcp_opts: [(
            "github".to_owned(),
            object(json!({
            "repositories": ["acme/api"], "permissions": {"contents": "read"}})),
        )]
        .into(),
        ..AgentGrant::default()
    };
    let bearer = format!("Bearer {}", grants.mint(grant, None).await.unwrap());
    let session = proxy.admit("github", &sender(&bearer)).await.unwrap();
    for _ in 0..2 {
        let names: Vec<_> = session.list_tools().await.unwrap().iter().map(|t| t["name"].clone()).collect();
        assert_eq!(names, ["get_file", "create_pull_request"]);
    }
    assert_eq!(fake.seen("tools/list").len(), 1, "the list is kept for a while");

    let denied = session.call_tool("push_files", Object::new()).await.unwrap();
    assert_eq!(
        denied,
        json!({
        "content": [{"type": "text", "text": "tool 'push_files' is not granted to this agent"}], "isError": true})
    );
    assert!(fake.seen("tools/call").is_empty());
    session.call_tool("get_file", object(json!({"path": "a"}))).await.unwrap();
    assert_eq!(
        fake.seen("tools/call"),
        [("Bearer ghs_inst42".into(), json!({"name": "get_file", "arguments": {"path": "a"}}))]
    );
    let minted = hub.api.bodies("POST /app/installations/42/access_tokens").await;
    assert_eq!(minted, [json!({"repositories": ["api"], "permissions": {"contents": "read"}})]);

    fake.refuse(9, 500);
    let error = session.call_tool("get_file", Object::new()).await.unwrap_err();
    assert_eq!(error, Error::Upstream("upstream MCP call failed".into()));
}

/// Whatever the grant says: a token knows no branches and no labels.
#[tokio::test]
async fn what_agents_never_do_does_not_reach_github() {
    let hub = Hub::start().await;
    let fake = FakeServer::start(&["push_files", "merge_pull_request", "issue_write", "add_issue_comment"]).await;
    let grants = grants();
    let github = McpIntegration { auth: McpAuth::GithubApp, ..server("github", fake.url()) };
    let servers = McpServers::new(vec![github], deps(Some(&hub)));
    let proxy = McpBroker::new(gate(&grants, false), servers.clone(), tickets(), Duration::from_secs(60));
    let mcp = [("github".to_owned(), vec!["*".to_owned()])].into();
    let bearer = format!("Bearer {}", grants.mint(AgentGrant { mcp, ..AgentGrant::default() }, None).await.unwrap());
    let session = proxy.admit("github", &sender(&bearer)).await.unwrap();
    let record = "<!-- carrier:approved head=abc123 base=staging -->";
    for (tool, arguments) in [
        ("push_files", json!({"branch": "main"})),
        ("merge_pull_request", json!({"pullNumber": 7})),
        ("issue_write", json!({"method": "create", "labels": ["carrier-approved"]})),
        ("add_issue_comment", json!({"issue_number": 7, "body": record})),
        ("drop_everything", json!({})),
    ] {
        let mut arguments = arguments;
        (arguments["owner"], arguments["repo"]) = (json!("acme"), json!("api"));
        let answer = session.call_tool(tool, object(arguments)).await.unwrap();
        assert_eq!(answer["isError"], true, "{tool}: {answer}");
    }
    assert!(fake.seen("tools/call").is_empty());
    // Nor does a workflow that hands on what an agent wrote.
    let upstream = servers.get("github").unwrap();
    let forged = upstream.call_tool("add_issue_comment", &object(json!({"body": record})), &Default::default()).await;
    assert!(matches!(forged, Err(Error::Forbidden(_))), "{forged:?}");

    let comment = json!({"owner": "acme", "repo": "api", "issue_number": 7, "body": "done"});
    session.call_tool("add_issue_comment", object(comment)).await.unwrap();
    assert_eq!(fake.seen("tools/call").len(), 1);
}

#[tokio::test]
async fn carriers_own_tools_need_a_grant_the_repository_and_write_access() {
    let hub = Hub::start().await;
    hub.diverged(&[("a", "100644", "1")], &[("a", "100644", "2")], &[("a", "100644", "3")]);
    let fake = FakeServer::start(&["get_file"]).await;
    let grants = grants();
    let pull = json!({"owner": "acme", "repo": "api", "pullNumber": 7});
    let mut files = pull.clone();
    files["head_sha"] = json!("abc123");
    files["message"] = json!("m");
    files["files"] = json!([{"path": "a"}]);
    let tools = [
        (ResolveTool::NAME, pull, "both sides changed the same lines"),
        (UploadTool::NAME, files, "waiting_for_files"),
    ];
    let write = json!({"repositories": ["acme/api"], "permissions": {"contents": "write"}});
    let cases = [
        ("*", None, McpAuth::GithubApp, write.clone(), true),
        ("*", None, McpAuth::GithubApp, json!({"repositories": ["acme/api"]}), true),
        ("get_*", None, McpAuth::GithubApp, write.clone(), false),
        ("*", Some("get_*"), McpAuth::GithubApp, write.clone(), false),
        ("*", None, McpAuth::GithubApp, json!({"permissions": {"contents": "write"}}), false),
        (
            "*",
            None,
            McpAuth::GithubApp,
            json!({"repositories": ["acme/api"], "permissions": {"contents": "read"}}),
            false,
        ),
        ("*", None, McpAuth::GithubApp, json!({"repositories": ["acme/api"], "permissions": {}}), false),
        ("*", None, McpAuth::None, write, false),
    ];
    for (granted, ceiling, auth, options, expected) in cases {
        let case = format!("{granted} {ceiling:?} {auth:?} {options}");
        let allowed_tools = ceiling.map(|glob| vec![glob.to_owned()]);
        let github = McpIntegration { auth, allowed_tools, ..server("github", fake.url()) };
        let servers = McpServers::new(vec![github], deps(Some(&hub)));
        let proxy = McpBroker::new(gate(&grants, false), servers, tickets(), Duration::from_secs(60));
        let grant = AgentGrant {
            mcp: [("github".to_owned(), vec![granted.to_owned()])].into(),
            mcp_opts: [("github".to_owned(), object(options))].into(),
            ..AgentGrant::default()
        };
        let bearer = format!("Bearer {}", grants.mint(grant, None).await.unwrap());
        let session = proxy.admit("github", &sender(&bearer)).await.unwrap();
        if let Ok(listed) = session.list_tools().await {
            for (tool, ..) in &tools {
                assert_eq!(listed.iter().any(|t| t["name"] == *tool), expected, "{tool} {case}");
            }
        }
        for (tool, arguments, answer) in &tools {
            let called = session.call_tool(tool, object(arguments.clone())).await;
            let works = called.is_ok_and(|called| called.to_string().contains(answer));
            assert_eq!(works, expected, "{tool} {case}");
        }
    }
    assert!(hub.writes().await.is_empty());
}

/// Read-only agents have it as well, without a change of their globs.
#[tokio::test]
async fn logs_of_checks_need_a_glob_and_the_permission_to_read_checks() {
    let hub = Hub::start().await;
    let fake = FakeServer::start(&["get_file"]).await;
    let grants = grants();
    let reads = json!({"repositories": ["acme/api"], "permissions": {"contents": "read", "pull_requests": "read", "checks": "read"}});
    for (granted, ceiling, auth, options, expected) in [
        ("get_*", None, McpAuth::GithubApp, reads.clone(), true),
        ("*", Some("get_*"), McpAuth::GithubApp, json!({"repositories": ["acme/api"]}), true),
        ("*", None, McpAuth::GithubApp, json!({}), true),
        ("get_issue*", None, McpAuth::GithubApp, reads.clone(), false),
        ("*", Some("list_*"), McpAuth::GithubApp, reads.clone(), false),
        ("*", None, McpAuth::GithubApp, json!({"permissions": {"contents": "read"}}), false),
        ("*", None, McpAuth::None, reads, false),
    ] {
        let case = format!("{granted} {ceiling:?} {auth:?} {options}");
        let allowed_tools = ceiling.map(|glob| vec![glob.to_owned()]);
        let github = McpIntegration { auth, allowed_tools, ..server("github", fake.url()) };
        let servers = McpServers::new(vec![github], deps(Some(&hub)));
        let proxy = McpBroker::new(gate(&grants, false), servers, tickets(), Duration::from_secs(60));
        let grant = AgentGrant {
            mcp: [("github".to_owned(), vec![granted.to_owned()])].into(),
            mcp_opts: [("github".to_owned(), object(options))].into(),
            ..AgentGrant::default()
        };
        let bearer = format!("Bearer {}", grants.mint(grant, None).await.unwrap());
        let session = proxy.admit("github", &sender(&bearer)).await.unwrap();
        let listed = session.list_tools().await.unwrap();
        assert_eq!(listed.iter().any(|tool| tool["name"] == CheckLogsTool::NAME), expected, "{case}");
        let arguments = object(json!({"owner": "acme", "repo": "api", "pullNumber": 7}));
        let called = session.call_tool(CheckLogsTool::NAME, arguments).await;
        let works = called.is_ok_and(|called| called.to_string().contains("no check failed"));
        assert_eq!(works, expected, "{case}");
    }
    assert!(hub.writes().await.is_empty());
}

/// The App comes from the grant, so from the workflow, and nowhere else.
#[tokio::test]
async fn the_grant_names_the_app_for_merges_with_workflow_files() {
    let ci = ".github/workflows/ci.yml";
    let file = |path: &'static str, content: &'static str| (path, "100644", content);
    let hub = Hub::with_second_app().await;
    hub.diverged(&[file("a", "1"), file(ci, "1")], &[file("a", "2"), file(ci, "1")], &[file("a", "3"), file(ci, "2")]);
    hub.merged_files(&[file("a", "23"), file(ci, "2")]);
    let fake = FakeServer::start(&["get_file"]).await;
    let grants = grants();
    let github = McpIntegration { auth: McpAuth::GithubApp, ..server("github", fake.url()) };
    let proxy = McpBroker::new(
        gate(&grants, false),
        McpServers::new(vec![github], deps(Some(&hub))),
        tickets(),
        Duration::from_secs(60),
    );
    let call = json!({"owner": "acme", "repo": "api", "pullNumber": 7, "head_sha": "abc123", "base_sha": "tip",
                      "files": [{"path": "a", "content": "23"}]});
    let mut chosen = call.clone();
    chosen["fallback_app"] = json!(SECOND);
    let named = json!({"repositories": ["acme/api"], "permissions": {"contents": "write"}, "fallback_app": SECOND});
    let mut unnamed = named.clone();
    unnamed.as_object_mut().unwrap().remove("fallback_app");
    for (options, arguments, answer) in [
        (unnamed.clone(), call.clone(), "A person has to merge the base branch"),
        (unnamed, chosen, "unknown field"),
        (named, call.clone(), "merged"),
    ] {
        assert!(hub.writes().await.is_empty());
        let grant = AgentGrant {
            mcp: [("github".to_owned(), vec!["*".to_owned()])].into(),
            mcp_opts: [("github".to_owned(), object(options))].into(),
            ..AgentGrant::default()
        };
        let bearer = format!("Bearer {}", grants.mint(grant, None).await.unwrap());
        let session = proxy.admit("github", &sender(&bearer)).await.unwrap();
        let result = session.call_tool(ResolveTool::NAME, object(arguments)).await.unwrap().to_string();
        assert!(result.contains(answer) && !result.contains("ghs_"), "{answer}: {result}");
    }
    assert_eq!(hub.writers().await, ["ghs_inst43"; 3]);

    // An App only `fix` may use: the grant says which workflow the agent is of.
    let written = hub.writes().await.len();
    let fix: WorkflowDefinition =
        serde_json::from_value(json!({"id": "fix", "created_at": "2026-12-01T10:00:00Z"})).unwrap();
    let stored = MemoryRepo::default();
    stored.put(&fix).await.unwrap();
    let only_fix = serde_json::from_value(json!({"allow": [{"workflows": ["fix"]}], "deny": []})).unwrap();
    hub.github.save_app_limits(SECOND, &only_fix, &stored, None).await.unwrap();
    let another = WorkflowRef { id: "other".into(), ..WorkflowRef::from(&fix) };
    for (workflow, answer) in [
        (None, "its allow list has no entry"),
        (Some(another), "its allow list has no entry for workflow 'other'"),
        (Some(WorkflowRef::from(&fix)), "merged"),
    ] {
        assert_eq!(hub.writes().await.len(), written);
        let mut options =
            json!({"repositories": ["acme/api"], "permissions": {"contents": "write"}, "fallback_app": SECOND});
        if let Some(workflow) = workflow {
            options["fallback_app_for"] = json!(workflow);
        }
        let grant = AgentGrant {
            // As older grants have it; an id proves nothing.
            workflow_id: "fix".into(),
            mcp: [("github".to_owned(), vec!["*".to_owned()])].into(),
            mcp_opts: [("github".to_owned(), object(options))].into(),
            ..AgentGrant::default()
        };
        let bearer = format!("Bearer {}", grants.mint(grant, None).await.unwrap());
        let session = proxy.admit("github", &sender(&bearer)).await.unwrap();
        let result = session.call_tool(ResolveTool::NAME, object(call.clone())).await.unwrap().to_string();
        assert!(result.contains(answer), "{answer}: {result}");
    }
}

#[tokio::test]
async fn unreadable_limits_do_not_mean_no_limits() {
    let fake = FakeServer::start(&["read"]).await;
    let grants = grants();
    let proxy = broker(gate(&grants, false), &[("tracker", true)], &fake);
    for permissions in [json!({}), json!("read"), json!([])] {
        let grant = AgentGrant {
            mcp: [("tracker".to_owned(), vec!["*".to_owned()])].into(),
            mcp_opts: [("tracker".to_owned(), object(json!({"permissions": permissions})))].into(),
            ..AgentGrant::default()
        };
        let bearer = format!("Bearer {}", grants.mint(grant, None).await.unwrap());
        let session = proxy.admit("tracker", &sender(&bearer)).await.unwrap();
        assert!(session.call_tool("read", Object::new()).await.is_err(), "{permissions}");
    }
    assert!(fake.seen("tools/call").is_empty());
}

#[test]
fn the_audit_line_names_the_agent_but_not_the_grant() {
    let grant = AgentGrant { run_id: "r".into(), jti: "0123456789abcdef".into(), ..AgentGrant::default() };
    let sender = Admitted { grant, identity: "pod:ns/x".into() };
    let mut record = Audit::new("mcp", "github").record(Some(&sender), "get_file", "ok", Some(200));
    record.as_object_mut().unwrap().remove("duration_ms").unwrap();
    assert_eq!(
        record,
        json!({
            "kind": "mcp", "run_id": "r", "scope": "", "agent_id": "", "grant": "0123456789ab", "identity": "pod:ns/x",
            "target": "github", "item": "get_file", "outcome": "ok", "status": 200,
        })
    );
    let record = Audit::new("mcp", "github").record_as("workflows", &sender, "merge_base_branch", "ok");
    assert_eq!((&record["app"], &record["run_id"]), (&json!("workflows"), &json!("r")));
}

struct Git {
    hub: Hub,
    device: Device,
    grants: Arc<GrantAuthority>,
    git_read: bool,
}

impl Git {
    async fn new(git_read: bool) -> Self {
        Self { hub: Hub::start().await, device: Device::new(), grants: grants(), git_read }
    }

    async fn ask(&self, options: Value, cnf: Object, proven: bool) -> Result<GitCredentials> {
        let github = McpIntegration {
            auth: McpAuth::GithubApp,
            git_read: self.git_read,
            ..server("github", "https://unused.example")
        };
        let servers = McpServers::new(vec![github], deps(Some(&self.hub)));
        let proxy = McpBroker::new(gate(&self.grants, false), servers, tickets(), Duration::ZERO);
        let grant = AgentGrant {
            mcp: [("github".to_owned(), vec!["*".to_owned()])].into(),
            mcp_opts: [("github".to_owned(), object(options))].into(),
            cnf,
            ..AgentGrant::default()
        };
        let token = self.grants.mint(grant, None).await.unwrap();
        let (bearer, proof) = (format!("Bearer {token}"), self.device.proof(&token));
        let sender = Sender { proof: proven.then_some(&*proof), ..sender(&bearer) };
        proxy.git_credentials("github", &sender).await
    }
}

#[tokio::test]
async fn git_credentials_read_only_the_listed_repositories() {
    let git = Git::new(true).await;
    for permissions in [Value::Null, json!({"contents": "write"})] {
        let options = json!({"repositories": ["acme/api"], "permissions": permissions});
        let GitCredentials(body) = git.ask(options, git.device.cnf(), true).await.unwrap();
        assert_eq!(body, "username=x-access-token\npassword=ghs_inst42\n");
    }
    let minted = git.hub.api.bodies("POST /app/installations/42/access_tokens").await;
    assert_eq!(minted, [json!({"repositories": ["api"], "permissions": {"contents": "read"}})]);
}

#[tokio::test]
async fn git_credentials_are_refused_unless_everything_fits() {
    let git = Git::new(true).await;
    let listed = json!({"repositories": ["acme/api"]});
    let cases = [
        (listed.clone(), Object::new(), true, FORBIDDEN),
        (listed.clone(), git.device.cnf(), false, FORBIDDEN),
        (json!({}), git.device.cnf(), true, "This step lists no github_repositories"),
        (
            json!({"repositories": ["acme/api"], "git_read": false}),
            git.device.cnf(),
            true,
            "Read-only git access is not granted to this agent",
        ),
        (
            json!({"repositories": ["acme/api"], "permissions": {"issues": "write"}}),
            git.device.cnf(),
            true,
            "Read-only git access is not granted to this agent",
        ),
    ];
    for (options, cnf, proven, why) in cases {
        let refused = git.ask(options.clone(), cnf, proven).await.err();
        assert_eq!(refused, Some(Error::Forbidden(why.into())), "{options}");
    }
    let off = Git::new(false).await;
    let refused = off.ask(listed, off.device.cnf(), true).await.err();
    assert_eq!(refused, Some(Error::NotFound("Not found".into())));
}

#[tokio::test]
async fn a_failed_mint_says_nothing_about_the_reason() {
    let git = Git::new(true).await;
    git.hub.api.on("POST /app/installations/42/access_tokens", 422, json!({"message": "internal detail"}));
    git.hub.api.on("GET /repos/acme/api/installation", 200, json!({"id": 42}));
    let refused = git.ask(json!({"repositories": ["acme/api"]}), git.device.cnf(), true).await.err();
    assert_eq!(refused, Some(Error::Upstream("Could not mint a GitHub token".into())));
}

#[tokio::test]
async fn a_failed_mint_names_the_steps_repository_without_access() {
    let git = Git::new(true).await;
    git.hub.api.on("POST /app/installations/42/access_tokens", 422, json!({"message": "internal detail"}));
    git.hub.api.on("GET /repos/acme/api/installation", 200, json!({"id": 42}));
    git.hub.api.on("GET /repos/acme/gone/installation", 404, json!({"message": "Not Found"}));
    let listed = json!({"repositories": ["acme/api", "acme/gone"]});
    let refused = git.ask(listed, git.device.cnf(), true).await.err().unwrap().to_string();
    assert!(refused.contains("no access to acme/gone:"), "{refused}");
    assert!(!refused.contains("acme/api") && !refused.contains("internal detail"), "{refused}");
}

struct Proxied {
    api: Api,
    proxy: LlmProxy,
    token: String,
}

impl Proxied {
    async fn new() -> Self {
        let api = Api::start().await;
        let endpoint = |name: &str, api_kind, key: &str| LlmEndpoint {
            name: name.into(),
            base_url: format!("{}/{name}/v1", api.url()),
            default_model: "m".into(),
            api: api_kind,
            credential: LlmCredential::Key(key.into()),
            allowed_models: Vec::new(),
        };
        let mut anthropic = endpoint("anthropic", LlmApi::Anthropic, "KEY");
        anthropic.allowed_models = vec!["claude-*".into()];
        let providers = vec![
            anthropic,
            endpoint("openrouter", LlmApi::OpenAi, "KEY"),
            endpoint("keyless", LlmApi::OpenAi, "NO_KEY"),
            endpoint("other", LlmApi::OpenAi, "KEY"),
        ];
        let secrets = Arc::new(Secrets([("KEY".to_owned(), "sk-real".to_owned())].into()));
        let grants = grants();
        let llm = [("anthropic", "*"), ("openrouter", "a/*"), ("keyless", "*")];
        let llm = llm.map(|(name, glob)| (name.to_owned(), vec![glob.to_owned()])).into();
        let token = grants.mint(AgentGrant { llm, ..AgentGrant::default() }, None).await.unwrap();
        let clients = LlmClients { http: clients().trusted, secrets, google: None };
        Self { proxy: LlmProxy::new(gate(&grants, false), providers, clients), api, token }
    }

    async fn post(&self, provider: &str, path: &str, token: &str, body: Value) -> Result<Forwarded, LlmRefusal> {
        let sender = Sender { method: "POST", url: URL, api_key: Some(token), ..Sender::default() };
        let headers = [
            ("content-type", "application/json"),
            ("x-api-key", token),
            ("anthropic-version", "2023-06-01"),
            ("cookie", "session=1"),
        ];
        let headers = headers.map(|(n, v)| (n.to_owned(), v.to_owned())).into();
        let body = body.to_string().into_bytes();
        self.proxy.forward(LlmRequest { provider, path, query: "beta=true", sender, headers, body }).await
    }
}

#[tokio::test]
async fn llm_requests_go_on_with_carriers_key() {
    let p = Proxied::new().await;
    p.api.on("POST /anthropic/v1/messages", 200, json!({"id": "msg"}));
    p.api.on("POST /openrouter/v1/chat/completions", 429, json!({"error": "slow down"}));
    let answer = p.post("anthropic", "v1/messages", &p.token, json!({"model": "claude-x"})).await.unwrap();
    assert_eq!(answer.status, 200);
    assert!(answer.headers.iter().any(|(name, _)| name == "content-type"));
    assert!(!answer.headers.iter().any(|(name, _)| name == "content-length"));
    assert_eq!(answer.body.json::<Value>().await.unwrap(), json!({"id": "msg"}));
    let answer = p.post("openrouter", "chat/completions", &p.token, json!({"model": "a/b"})).await.unwrap();
    assert_eq!(answer.status, 429, "the provider's errors are the agent's to handle");

    let sent = p.api.requests().await;
    let header = |i: usize, name: &str| sent[i].headers.get(name).map(|v| v.to_str().unwrap().to_owned());
    assert_eq!(header(0, "x-api-key").as_deref(), Some("sk-real"));
    assert_eq!(header(0, "anthropic-version").as_deref(), Some("2023-06-01"));
    assert_eq!(header(1, "authorization").as_deref(), Some("Bearer sk-real"));
    assert_eq!(sent[0].url.query(), Some("beta=true"));
    for request in &sent {
        assert!(!format!("{:?}", request.headers).contains(&p.token), "the grant stays here");
        assert!(request.headers.get("cookie").is_none());
    }
}

#[tokio::test]
async fn llm_requests_beyond_the_grant_are_refused() {
    let p = Proxied::new().await;
    let claude = || json!({"model": "claude-x"});
    let cases = [
        ("anthropic", "v1/messages", "sk-guess", claude(), 401, "authentication_error"),
        ("other", "v1/chat/completions", &*p.token, claude(), 403, "permission_error"),
        ("unknown", "v1/chat/completions", &*p.token, claude(), 403, "permission_error"),
        ("anthropic", "v1/messages", &*p.token, json!({"model": "gpt-4o"}), 403, "permission_error"),
        ("openrouter", "v1/chat/completions", &*p.token, json!({"model": "b/x"}), 403, "permission_error"),
        ("anthropic", "v1/messages", &*p.token, json!({}), 400, "invalid_request_error"),
        ("anthropic", "../other/v1/messages", &*p.token, claude(), 400, "invalid_request_error"),
        ("anthropic", "%2E%2e/other", &*p.token, claude(), 400, "invalid_request_error"),
        ("keyless", "v1/chat/completions", &*p.token, claude(), 503, "api_error"),
    ];
    for (provider, path, token, body, status, kind) in cases {
        let refusal = p.post(provider, path, token, body).await.err().unwrap();
        assert_eq!((refusal.status, refusal.kind), (status, kind), "{provider} {path}: {refusal:?}");
        assert_eq!(refusal.body()["error"]["type"], kind);
    }
    assert!(p.api.requests().await.is_empty());
}
