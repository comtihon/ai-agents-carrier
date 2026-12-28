//! The configured MCP servers and one way to call each.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use carrier_core::integrations::{McpAuth, McpIntegration, McpTransport};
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
use crate::github::{forges_approval, GitHub, Permissions};
use crate::shared::http::{context, ApiResult};

/// Everything done in one session, a slow tool included.
const TIMEOUT: Duration = Duration::from_secs(300);
/// Besides what every child process gets: where `uvx` keeps its downloads.
const EXTRA_ENV: &str = "UV_CACHE_DIR";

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
    pub server: McpIntegration,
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
        // Steps of workflows hand on what agents and strangers wrote, too.
        if self.server.auth == McpAuth::GithubApp && forges_approval(tool, arguments) {
            return Err(Error::Forbidden("only carrier writes what looks like its approval".into()));
        }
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
        match self.server.transport {
            McpTransport::StreamableHttp => self.ask_http(&ask, narrowing).await.map_err(named),
            McpTransport::Stdio => self.ask_process(&ask).await.map_err(named),
            McpTransport::Sse => Err(Error::Unavailable(format!(
                "MCP server '{}' uses the 'sse' transport, which is not supported; use streamable_http",
                self.server.name
            ))),
        }
    }

    async fn ask_http(&self, ask: &Ask<'_>, narrowing: &Narrowing) -> Result<Value> {
        let mut fresh = self.server.auth != McpAuth::GithubApp;
        loop {
            let answer = match self.open(narrowing).await? {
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

    async fn open(&self, narrowing: &Narrowing) -> Result<ApiResult<HttpSession>> {
        let url = self.server.url.as_deref().unwrap_or_default();
        let token = match self.server.auth {
            McpAuth::None => None,
            McpAuth::Bearer => self.key().await?,
            McpAuth::GithubApp => {
                Some(self.github()?.installation_token(&narrowing.repositories, &narrowing.permissions).await?)
            }
        };
        let headers = token.map(|token| ("authorization", format!("Bearer {token}"))).into_iter().collect();
        Ok(HttpSession::open(self.deps.http.clone(), url, headers, TIMEOUT).await)
    }

    /// The bearer token, if one is set.
    async fn key(&self) -> Result<Option<String>> {
        let key = self.server.resolve_api_key(&*self.deps.secrets).await?;
        if let Some(key) = &key {
            masker().add(key);
        }
        Ok(key)
    }

    /// Whether it has all it needs. A server without a token must declare
    /// `auth: none`, or it is incomplete.
    pub(super) async fn configured(&self) -> bool {
        let minted = self.server.transport != McpTransport::Stdio && self.server.auth == McpAuth::GithubApp;
        let can_mint = async {
            match &self.deps.github {
                Some(github) => github.can_mint_tokens().await,
                None => false,
            }
        };
        self.server.is_configured(&*self.deps.secrets).await && (!minted || can_mint.await)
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
        let command = self.server.command.as_deref().unwrap_or_default();
        StdioServer::start(&self.server.name, command, &self.server.args, &self.environment().await?).await
    }

    /// No secret of carrier except the ones the declaration names.
    pub(super) async fn environment(&self) -> Result<BTreeMap<String, String>> {
        let mut extra: BTreeMap<_, _> =
            self.server.env.iter().map(|(name, value)| (name.clone(), value.expose().to_owned())).collect();
        if let Ok(cache) = std::env::var(EXTRA_ENV) {
            extra.entry(EXTRA_ENV.into()).or_insert(cache);
        }
        let named = self.server.named_env(&*self.deps.secrets).await?;
        named.values().for_each(|value| masker().add(value));
        extra.extend(named);
        Ok(child_env(std::env::vars(), extra))
    }
}

/// Every configured server.
#[derive(Clone)]
pub struct McpServers(Arc<Vec<Arc<Upstream>>>);

impl McpServers {
    /// `servers` in the order of the configuration.
    pub fn new(servers: Vec<McpIntegration>, deps: McpDeps) -> Self {
        let upstream = |server| Arc::new(Upstream { server, deps: deps.clone(), process: Mutex::default() });
        Self(Arc::new(servers.into_iter().map(upstream).collect()))
    }

    /// All of them, also those switched off.
    pub fn all(&self) -> &[Arc<Upstream>] {
        &self.0
    }

    /// Those that can be used.
    pub fn usable(&self) -> impl Iterator<Item = &Arc<Upstream>> {
        self.0.iter().filter(|u| u.server.enabled && u.server.has_target())
    }

    /// The usable server called `name`.
    pub fn get(&self, name: &str) -> Option<&Arc<Upstream>> {
        self.usable().find(|u| u.server.name == name)
    }
}
