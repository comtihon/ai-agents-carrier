use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::McpTools;
use carrier_core::{json, Error, Object, Result, Value};
use futures::FutureExt;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::github::fixture::Hub;
use crate::testing::{clients, object, Secrets};

/// An MCP server over HTTP that remembers what it was sent.
pub struct FakeServer {
    server: MockServer,
    state: Arc<FakeState>,
}

#[derive(Default)]
struct FakeState {
    tools: Mutex<Vec<String>>,
    /// `Authorization` and message of every request.
    seen: Mutex<Vec<(String, Value)>>,
    /// How many requests get this status before the server works.
    refuse: Mutex<(u32, u16)>,
    events: bool,
}

struct Tools(Vec<String>);

#[async_trait]
impl McpService for Tools {
    fn name(&self) -> &str {
        "fake"
    }
    async fn list_tools(&self) -> Result<Vec<Value>> {
        let tool = |name| json!({"name": name, "description": format!("{name}!"), "inputSchema": {"type": "object"}});
        Ok(self.0.iter().map(tool).collect())
    }
    async fn call_tool(&self, name: &str, arguments: Object) -> Result<Value> {
        if name == "broken" {
            return Err(Error::Upstream("out of order".into()));
        }
        Ok(json!({"content": [{"type": "text", "text": format!("{name} {}", Value::Object(arguments))}]}))
    }
}

impl FakeServer {
    pub async fn start(tools: &[&str]) -> Self {
        Self::with(tools, false).await
    }

    async fn with(tools: &[&str], events: bool) -> Self {
        let server = MockServer::start().await;
        let state = Arc::new(FakeState { events, ..FakeState::default() });
        let script = Arc::clone(&state);
        Mock::given(wiremock::matchers::any())
            .respond_with(move |request: &Request| script.answer(request))
            .mount(&server)
            .await;
        let fake = Self { server, state };
        fake.offer(tools);
        fake
    }

    pub fn offer(&self, tools: &[&str]) {
        *self.state.tools.lock().unwrap() = tools.iter().map(|t| (*t).to_owned()).collect();
    }

    pub fn refuse(&self, times: u32, status: u16) {
        *self.state.refuse.lock().unwrap() = (times, status);
    }

    /// Authorization and parameters of the calls of `method`.
    pub fn seen(&self, method: &str) -> Vec<(String, Value)> {
        let seen = self.state.seen.lock().unwrap();
        seen.iter().filter(|(_, m)| m["method"] == method).map(|(a, m)| (a.clone(), m["params"].clone())).collect()
    }

    pub fn transport(&self) -> McpTransport {
        McpTransport::Http { url: format!("{}/mcp", self.server.uri()) }
    }
}

impl FakeState {
    fn answer(&self, request: &Request) -> ResponseTemplate {
        let header = |name: &str| request.headers.get(name).map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
        let mut refuse = self.refuse.lock().unwrap();
        if refuse.0 > 0 {
            refuse.0 -= 1;
            return ResponseTemplate::new(refuse.1).set_body_string("no");
        }
        if request.method.as_str() == "DELETE" {
            return ResponseTemplate::new(204);
        }
        let message: Value = serde_json::from_slice(&request.body).unwrap();
        self.seen.lock().unwrap().push((header("authorization"), message.clone()));
        let first = message["method"] == "initialize";
        assert_eq!(header("mcp-session-id"), if first { "" } else { "s-1" }, "{message}");
        let service = Tools(self.tools.lock().unwrap().clone());
        let answer = match respond(&service, &message).now_or_never().unwrap() {
            None => ResponseTemplate::new(202),
            Some(answer) if self.events => {
                let noise = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}});
                let body = format!("event: message\ndata: {noise}\n\nevent: message\ndata: {answer}\n\n");
                ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
            }
            Some(answer) => ResponseTemplate::new(200).set_body_json(answer),
        };
        answer.insert_header("mcp-session-id", "s-1")
    }
}

pub fn server(name: &str, transport: McpTransport) -> McpServer {
    McpServer {
        name: name.into(),
        enabled: true,
        transport,
        auth: McpAuth::None,
        eager: true,
        brokered: true,
        allowed_tools: None,
        git_read: false,
    }
}

pub fn deps(github: Option<&Hub>) -> McpDeps {
    let secrets = Secrets([("TRACKER_TOKEN".to_owned(), "tracker-secret".to_owned())].into());
    McpDeps { http: clients().trusted, secrets: Arc::new(secrets), github: github.map(|hub| hub.github.clone()) }
}

fn servers(list: Vec<McpServer>) -> McpServers {
    McpServers::new(list, deps(None))
}

async fn names(registry: &McpRegistry) -> Vec<String> {
    registry.list().await.unwrap().into_iter().map(|t| t.name).collect()
}

#[tokio::test]
async fn tools_are_listed_and_called_with_the_key_of_their_server() {
    for events in [false, true] {
        let tracker = FakeServer::with(&["search", "read"], events).await;
        let other = FakeServer::with(&["read", "write"], events).await;
        let key = McpAuth::Bearer(Some(ApiKey::Named("TRACKER_TOKEN".into())));
        let unreachable = McpTransport::Http { url: "http://127.0.0.1:1/mcp".into() };
        let registry = McpRegistry::new(servers(vec![
            McpServer { enabled: false, ..server("off", other.transport()) },
            server("down", unreachable),
            McpServer { auth: key, ..server("tracker", tracker.transport()) },
            server("other", other.transport()),
        ]));
        assert_eq!(names(&registry).await, ["search", "read", "write"], "a server that is down hides no other");
        assert_eq!(registry.server_of("read").as_deref(), Some("tracker"), "the first server wins");
        let result = registry.call("read", object(json!({"id": 7}))).await.unwrap();
        assert_eq!(result["content"][0]["text"], r#"read {"id":7}"#);
        assert_eq!(
            tracker.seen("tools/call"),
            [("Bearer tracker-secret".into(), json!({"name": "read", "arguments": {"id": 7}}))]
        );
        assert_eq!(other.seen("tools/list")[0].0, "", "no key for a server without one");
        let missing = registry.call("nope", Object::new()).await.unwrap_err();
        assert!(matches!(&missing, Error::NotFound(m) if m.contains("'nope'")), "{missing}");
    }
}

#[tokio::test]
async fn refreshing_replaces_the_tools_of_one_server() {
    let own = FakeServer::start(&["old", "kept"]).await;
    let registry = McpRegistry::new(servers(vec![McpServer { eager: false, ..server("own", own.transport()) }]));
    assert!(names(&registry).await.is_empty(), "not loaded before it is asked for");
    registry.refresh("own").await.unwrap();
    assert_eq!(names(&registry).await, ["old", "kept"]);
    own.offer(&["kept", "new"]);
    registry.refresh("own").await.unwrap();
    assert_eq!(names(&registry).await, ["kept", "new"]);
    // A failure keeps what was known.
    own.refuse(1, 500);
    assert!(matches!(registry.refresh("own").await, Err(Error::Unavailable(_))));
    assert_eq!(names(&registry).await, ["kept", "new"]);
    registry.refresh("unknown").await.unwrap();
}

#[tokio::test]
async fn a_server_that_was_down_at_first_is_tried_again() {
    let late = FakeServer::start(&["search"]).await;
    late.refuse(1, 503);
    let registry = McpRegistry::new(servers(vec![server("late", late.transport())]));
    assert!(names(&registry).await.is_empty());
    assert!(names(&registry).await.is_empty(), "not at every step");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    assert_eq!(names(&registry).await, ["search"]);
}

#[tokio::test]
async fn a_revoked_installation_token_is_replaced_once() {
    let hub = Hub::start().await;
    let fake = FakeServer::start(&["get_file"]).await;
    let github = McpServer { auth: McpAuth::GitHubApp, ..server("github", fake.transport()) };
    let servers = McpServers::new(vec![github], deps(Some(&hub)));
    let upstream = servers.get("github").unwrap();
    let mints = || async { hub.api.calls("POST /app/installations/42/access_tokens").await.len() };
    fake.refuse(1, 401);
    upstream.list_tools(&Narrowing::default()).await.unwrap();
    assert_eq!(fake.seen("tools/list")[0].0, "Bearer ghs_inst42");
    assert_eq!(mints().await, 2);
    fake.refuse(5, 401);
    let error = upstream.list_tools(&Narrowing::default()).await.unwrap_err();
    assert!(error.to_string().contains("MCP server 'github'"), "{error}");
    assert_eq!(mints().await, 3, "one retry, not a loop");
}

#[tokio::test]
async fn unsupported_and_failing_servers_say_so() {
    let old = servers(vec![server("old", McpTransport::Sse { url: "http://x".into() })]);
    let error = old.get("old").unwrap().list_tools(&Narrowing::default()).await.unwrap_err();
    assert!(error.to_string().contains("'sse' transport, which is not supported"), "{error}");

    let missing = stdio("carrier-no-such-program", &[]);
    let error = servers(vec![missing]).all()[0].list_tools(&Narrowing::default()).await.unwrap_err();
    assert!(error.to_string().contains("stdio MCP server 'jira' is not running"), "{error}");

    let fake = FakeServer::start(&["broken"]).await;
    let registry = McpRegistry::new(servers(vec![server("fake", fake.transport())]));
    registry.load().await;
    let result = registry.call("broken", Object::new()).await.unwrap();
    assert_eq!(result["isError"], true, "a failed tool is a result");
}

fn stdio(command: &str, args: &[&str]) -> McpServer {
    let transport = McpTransport::Stdio {
        command: command.into(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        env: BTreeMap::from([("SITE".into(), "https://x".into())]),
        env_from_config: BTreeMap::from([
            ("JIRA_API_TOKEN".into(), "TRACKER_TOKEN".into()),
            ("UNSET".into(), "NOT_CONFIGURED".into()),
        ]),
    };
    server("jira", transport)
}

/// The child process of the next test, not a test.
#[test]
#[ignore = "a server for another test"]
fn stdio_child() {
    let service = Tools(vec!["env".into(), "die".into()]);
    println!("a banner");
    for line in std::io::stdin().lock().lines() {
        let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if message["params"]["name"] == "die" {
            return;
        }
        let answer = if message["params"]["name"] == "env" {
            let env: BTreeMap<String, String> = std::env::vars().collect();
            Some(json!({"jsonrpc": "2.0", "id": message["id"], "result": {"env": env, "pid": std::process::id()}}))
        } else {
            respond(&service, &message).now_or_never().unwrap()
        };
        if let Some(answer) = answer {
            println!("{answer}");
            std::io::stdout().flush().unwrap();
        }
    }
}

#[tokio::test]
async fn a_stdio_server_keeps_running_and_sees_no_secret_of_carrier() {
    let exe = std::env::current_exe().unwrap();
    let args = ["mcp::tests::stdio_child", "--exact", "--ignored", "--nocapture"];
    let registry = McpRegistry::new(servers(vec![stdio(exe.to_str().unwrap(), &args)]));
    assert_eq!(names(&registry).await, ["env", "die"]);
    let first = registry.call("env", Object::new()).await.unwrap();
    let env = &first["env"];
    assert_eq!(env["JIRA_API_TOKEN"], "tracker-secret");
    assert_eq!(env["SITE"], "https://x");
    assert!(env.get("UNSET").is_none());
    // Cargo sets it for this process.
    assert!(std::env::var("CARGO_MANIFEST_DIR").is_ok());
    assert!(env.get("CARGO_MANIFEST_DIR").is_none(), "{env}");
    assert_eq!(registry.call("env", Object::new()).await.unwrap()["pid"], first["pid"]);
    // A process that ends is started again for the next call.
    assert!(matches!(registry.call("die", Object::new()).await, Err(Error::Unavailable(_))));
    assert_ne!(registry.call("env", Object::new()).await.unwrap()["pid"], first["pid"]);
}

#[tokio::test]
async fn the_picker_shows_what_is_complete() {
    let http = || McpTransport::Http { url: "https://mcp.example/mcp".into() };
    let bearer = |key| McpAuth::Bearer(key);
    let named = |name: &str| bearer(Some(ApiKey::Named(name.into())));
    let empty = McpTransport::Http { url: String::new() };
    let servers = servers(vec![
        server("open", http()),
        McpServer { auth: named("TRACKER_TOKEN"), ..server("tracker", http()) },
        McpServer { auth: named("NOT_CONFIGURED"), ..server("keyless", http()) },
        McpServer { auth: bearer(None), ..server("undeclared", http()) },
        McpServer { auth: McpAuth::GitHubApp, ..server("github", http()) },
        McpServer { enabled: false, ..stdio("uvx", &[]) },
        server("empty", empty),
        server("datasources", http()),
    ]);
    let found: Vec<_> = candidates(&servers).await.into_iter().map(|c| (c.name, c.configured)).collect();
    let expected = [
        ("open", true),
        ("tracker", true),
        ("keyless", false),
        ("undeclared", false),
        ("github", false),
        ("jira", true),
        ("empty", false),
    ];
    assert_eq!(found, expected.map(|(name, configured)| (name.to_owned(), configured)));
    let jira = &candidates(&servers).await[5];
    assert_eq!(json!(jira), json!({"name": "jira", "enabled": false, "transport": "stdio", "configured": true}));
}

#[tokio::test]
async fn the_access_catalogue_names_levels_but_no_address() {
    let hub = Hub::start().await;
    let http = || McpTransport::Http { url: "https://mcp.example/mcp".into() };
    let github = McpServer {
        auth: McpAuth::GitHubApp,
        allowed_tools: Some(vec!["get_*".into()]),
        git_read: true,
        ..server("github", http())
    };
    let presets = |ceiling: Option<&[String]>| json!({"full": {"tools": ceiling}});
    let list = vec![github, server("tracker", http()), server("brain", http()), server("datasources", http())];
    let servers = McpServers::new(list, deps(Some(&hub)));
    let view = json!(access_catalogue(&servers, presets, None).await);
    assert_eq!(
        view["integrations"],
        json!([
            {"name": "github", "enabled": true, "auth": "github_app", "transport": "streamable_http", "brokered": true,
             "allowed_tools": ["get_*"], "git_read": true, "presets": {"full": {"tools": ["get_*"]}}},
            {"name": "tracker", "enabled": true, "auth": "none", "transport": "streamable_http", "brokered": true,
             "allowed_tools": null, "git_read": false,
             "presets": {"full": {"tools": null, "permissions": null, "git_read": false}}},
        ])
    );
    assert_eq!(view["github_app_permissions"]["source"], "static");
    assert_eq!(view["github_app_permissions"]["names"].as_array().unwrap().len(), 9);
    assert!(!view.to_string().contains("mcp.example"));

    let mut installation = crate::github::fixture::installation();
    installation["permissions"] = json!({"contents": "write", "issues": "read"});
    hub.api.on("GET /app/installations/42", 200, installation.clone());
    hub.api.on("GET /app/installations", 200, json!([installation]));
    let view = json!(access_catalogue(&servers, presets, Some(&hub.github)).await);
    assert_eq!(
        view["github_app_permissions"],
        json!({
            "source": "installation", "permissions": {"contents": "write", "issues": "read"},
            "names": ["contents", "issues"],
        })
    );
}

#[tokio::test]
async fn clients_get_json_rpc_answers() {
    let service = Tools(vec!["a".into()]);
    let ask = |message: Value| respond(&service, &message).now_or_never().unwrap();
    assert_eq!(ask(json!({"jsonrpc": "2.0", "method": "notifications/initialized"})), None);
    let hello = ask(json!({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
    assert_eq!(hello["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(ask(json!({"id": "x", "method": "ping"})).unwrap(), json!({"jsonrpc": "2.0", "id": "x", "result": {}}));
    for (message, code) in [
        (json!({"id": 1, "method": "resources/list"}), -32601),
        (json!({"id": 1}), -32600),
        (json!({"id": 1, "method": "tools/call", "params": {"name": "a", "arguments": []}}), -32602),
    ] {
        assert_eq!(ask(message).unwrap()["error"]["code"], code);
    }
}
