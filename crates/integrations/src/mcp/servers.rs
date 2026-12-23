//! The configured MCP servers and one way to call each.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::ports::SecretSource;
use carrier_core::{Error, Object, Result, Value};
use carrier_net::child_env::child_env;
use carrier_net::mask::masker;
use carrier_net::HttpClient;
use serde::Serialize;
use tokio::sync::Mutex;

use super::http::HttpSession;
use super::protocol::{call_tool, list_tools, Rpc};
use super::stdio::StdioServer;
use crate::github::{GitHub, Permissions};
use crate::shared::http::{context, ApiResult};

/// Everything done in one session, a slow tool included.
const TIMEOUT: Duration = Duration::from_secs(300);
/// Besides what every child process gets: where `uvx` keeps its downloads.
const EXTRA_ENV: &str = "UV_CACHE_DIR";

/// How a server is reached.
#[derive(Clone, PartialEq, Eq)]
pub enum McpTransport {
    /// Streamable HTTP.
    Http {
        /// The endpoint.
        url: String,
    },
    /// HTTP with separate event stream, which MCP has replaced. Not
    /// supported: calls fail and say so.
    Sse {
        /// The endpoint.
        url: String,
    },
    /// A process carrier runs.
    Stdio {
        /// The program.
        command: String,
        /// Its arguments.
        args: Vec<String>,
        /// Its variables, besides a few harmless ones of carrier.
        env: BTreeMap<String, String>,
        /// Variable → configuration name its value is read from.
        env_from_config: BTreeMap<String, String>,
    },
}

/// Where an API key is.
#[derive(Clone, PartialEq, Eq)]
pub enum ApiKey {
    /// In the declaration, for local development.
    Inline(String),
    /// Under this configuration name.
    Named(String),
}

/// How carrier authenticates to an HTTP server.
#[derive(Clone, PartialEq, Eq)]
pub enum McpAuth {
    /// Not at all.
    None,
    /// With a bearer token, if one is set.
    Bearer(Option<ApiKey>),
    /// With an installation token of the GitHub App, minted for each use.
    GitHubApp,
}

/// One entry of `MCP_INTEGRATIONS`.
#[derive(Clone)]
pub struct McpServer {
    /// Its name.
    pub name: String,
    /// Off: listed, but nobody can use it.
    pub enabled: bool,
    /// How it is reached.
    pub transport: McpTransport,
    /// How carrier authenticates.
    pub auth: McpAuth,
    /// Load its tools at startup. Off for servers this process hosts itself.
    pub eager: bool,
    /// Agents reach it only through the broker.
    pub brokered: bool,
    /// Globs of the tools agents may ever call; `None` = all.
    pub allowed_tools: Option<Vec<String>>,
    /// Hand out read-only git credentials (GitHub App servers).
    pub git_read: bool,
}

impl McpServer {
    pub(super) fn complete(&self) -> bool {
        match &self.transport {
            McpTransport::Http { url } | McpTransport::Sse { url } => !url.is_empty(),
            McpTransport::Stdio { command, .. } => !command.is_empty(),
        }
    }

    pub(super) fn transport_name(&self) -> &'static str {
        match self.transport {
            McpTransport::Http { .. } => "streamable_http",
            McpTransport::Sse { .. } => "sse",
            McpTransport::Stdio { .. } => "stdio",
        }
    }

    pub(super) fn auth_name(&self) -> &'static str {
        match self.auth {
            McpAuth::None => "none",
            McpAuth::Bearer(_) => "bearer",
            McpAuth::GitHubApp => "github_app",
        }
    }

    pub(super) fn offers_git(&self) -> bool {
        self.git_read && self.auth == McpAuth::GitHubApp
    }
}

/// What servers are called with.
#[derive(Clone)]
pub struct McpDeps {
    /// For the addresses in the deployment's configuration.
    pub http: HttpClient,
    /// API keys and variables of stdio servers.
    pub secrets: Arc<dyn SecretSource>,
    /// Mints the tokens of GitHub App servers.
    pub github: Option<Arc<GitHub>>,
}

/// Limits of the installation token for one use. Empty = no limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Narrowing {
    /// `owner/name` of the repositories.
    pub repositories: Vec<String>,
    /// Permission levels.
    pub permissions: Permissions,
}

/// One server, ready to be called.
pub struct Upstream {
    /// Its declaration.
    pub server: McpServer,
    deps: McpDeps,
    process: Mutex<Option<StdioServer>>,
}

enum Ask<'a> {
    List,
    Call(&'a str, &'a Object),
}

impl Ask<'_> {
    async fn send(&self, rpc: &mut dyn Rpc) -> ApiResult<Value> {
        match self {
            Self::List => list_tools(rpc).await.map(Value::Array),
            Self::Call(name, arguments) => call_tool(rpc, name, arguments).await,
        }
    }
}

impl Upstream {
    /// Its tools, as it describes them.
    pub async fn list_tools(&self, narrowing: &Narrowing) -> Result<Vec<Value>> {
        match self.ask(Ask::List, narrowing).await? {
            Value::Array(tools) => Ok(tools),
            _ => Ok(Vec::new()),
        }
    }

    /// Call a tool; the raw result, which may say `isError`.
    pub async fn call_tool(&self, tool: &str, arguments: &Object, narrowing: &Narrowing) -> Result<Value> {
        self.ask(Ask::Call(tool, arguments), narrowing).await
    }

    /// Installation tokens for this server.
    pub(super) fn github(&self) -> Result<&GitHub> {
        self.deps.github.as_deref().ok_or_else(|| {
            Error::Unavailable(format!("MCP server '{}' needs the GitHub App, which is not set up", self.server.name))
        })
    }

    async fn ask(&self, ask: Ask<'_>, narrowing: &Narrowing) -> Result<Value> {
        let named = |error| context(&format!("MCP server '{}'", self.server.name), error);
        match &self.server.transport {
            McpTransport::Http { url } => self.ask_http(url, &ask, narrowing).await.map_err(named),
            McpTransport::Stdio { .. } => self.ask_process(&ask).await.map_err(named),
            McpTransport::Sse { .. } => Err(Error::Unavailable(format!(
                "MCP server '{}' uses the 'sse' transport, which is not supported; use streamable_http",
                self.server.name
            ))),
        }
    }

    async fn ask_http(&self, url: &str, ask: &Ask<'_>, narrowing: &Narrowing) -> Result<Value> {
        let mut fresh = self.server.auth != McpAuth::GitHubApp;
        loop {
            let answer = match self.open(url, narrowing).await? {
                Ok(mut session) => {
                    let answer = ask.send(&mut session).await;
                    session.close().await;
                    answer
                }
                Err(refused) => Err(refused),
            };
            match answer {
                // Revoked before it expired: once more with a new token.
                Err(error) if error.is(401) && !fresh => {
                    self.github()?.invalidate_token(&narrowing.repositories, &narrowing.permissions).await?;
                    fresh = true;
                }
                answer => return Ok(answer?),
            }
        }
    }

    async fn open(&self, url: &str, narrowing: &Narrowing) -> Result<ApiResult<HttpSession>> {
        let token = match &self.server.auth {
            McpAuth::None => None,
            McpAuth::Bearer(key) => self.key(key.as_ref()).await?,
            McpAuth::GitHubApp => {
                Some(self.github()?.installation_token(&narrowing.repositories, &narrowing.permissions).await?)
            }
        };
        let headers = token.map(|token| ("authorization", format!("Bearer {token}"))).into_iter().collect();
        Ok(HttpSession::open(self.deps.http.clone(), url, headers, TIMEOUT).await)
    }

    /// The bearer token, if one is set.
    pub(super) async fn key(&self, key: Option<&ApiKey>) -> Result<Option<String>> {
        let key = match key {
            None => None,
            Some(ApiKey::Inline(key)) => Some(key.clone()),
            Some(ApiKey::Named(name)) => self.deps.secrets.get(name).await?,
        };
        let key = key.filter(|k| !k.is_empty());
        if let Some(key) = &key {
            masker().add(key);
        }
        Ok(key)
    }

    /// Calls to a process are made one after another. It is put back only
    /// after a complete exchange, so an abandoned call cannot leave half a
    /// message in its pipe.
    async fn ask_process(&self, ask: &Ask<'_>) -> Result<Value> {
        let mut slot = self.process.lock().await;
        let mut process = match slot.take() {
            Some(process) => process,
            None => self.start().await?,
        };
        let answer = ask.send(&mut process).await;
        if !answer.as_ref().is_err_and(|e| e.error.is_transient()) {
            *slot = Some(process);
        }
        Ok(answer?)
    }

    async fn start(&self) -> Result<StdioServer> {
        let McpTransport::Stdio { command, args, .. } = &self.server.transport else {
            return Err(Error::internal("not a stdio server"));
        };
        StdioServer::start(&self.server.name, command, args, &self.environment().await?).await
    }

    /// No secret of carrier except the ones the declaration names.
    pub(super) async fn environment(&self) -> Result<BTreeMap<String, String>> {
        let McpTransport::Stdio { env, env_from_config, .. } = &self.server.transport else {
            return Ok(BTreeMap::new());
        };
        let mut extra = env.clone();
        if let Ok(cache) = std::env::var(EXTRA_ENV) {
            extra.entry(EXTRA_ENV.into()).or_insert(cache);
        }
        for (variable, name) in env_from_config {
            if let Some(value) = self.deps.secrets.get(name).await?.filter(|v| !v.is_empty()) {
                masker().add(&value);
                extra.insert(variable.clone(), value);
            }
        }
        Ok(child_env(std::env::vars(), extra))
    }
}

/// Every configured server.
#[derive(Clone)]
pub struct McpServers(Arc<Vec<Arc<Upstream>>>);

impl McpServers {
    /// `servers` in the order of the configuration.
    pub fn new(servers: Vec<McpServer>, deps: McpDeps) -> Self {
        let upstream = |server| Arc::new(Upstream { server, deps: deps.clone(), process: Mutex::default() });
        Self(Arc::new(servers.into_iter().map(upstream).collect()))
    }

    /// All of them, also those switched off.
    pub fn all(&self) -> &[Arc<Upstream>] {
        &self.0
    }

    /// Those that can be used.
    pub fn usable(&self) -> impl Iterator<Item = &Arc<Upstream>> {
        self.0.iter().filter(|u| u.server.enabled && u.server.complete())
    }

    /// The usable server called `name`.
    pub fn get(&self, name: &str) -> Option<&Arc<Upstream>> {
        self.usable().find(|u| u.server.name == name)
    }
}
