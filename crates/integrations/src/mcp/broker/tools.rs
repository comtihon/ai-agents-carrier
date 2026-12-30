//! MCP servers for agents: filtered tools, carrier's credentials.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_auth::grants::GrantAuthority;
use carrier_core::integrations::McpAuth;
use carrier_core::model::WorkflowRef;
use carrier_core::ports::{glob_match, KeyValueStore};
use carrier_core::{json, Error, Object, Result, Value};
use serde::Deserialize as _;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::uploads::Announced;
use super::{Admitted, Audit, Gate, Sender, FORBIDDEN, UNVERIFIED};
use crate::github::{
    is_known, refusal, AgentAccess, Called, CheckLogsTool, Permissions, ResolveTool, UploadTool, NO_ACCESS,
};
use crate::mcp::serve::{failed_call, McpService};
use crate::mcp::servers::{McpServers, Narrowing, Upstream};
use crate::shared::json::{string_list, text};

/// The tools of each server, and when they were read.
type ToolLists = Arc<Mutex<HashMap<String, (Vec<Value>, Instant)>>>;

/// Tools of a GitHub App server that carrier itself answers.
const OWN_TOOLS: [&str; 3] = [ResolveTool::NAME, UploadTool::NAME, CheckLogsTool::NAME];

/// `/mcp/proxy/<server>` without its HTTP part.
pub struct McpBroker {
    gate: Gate,
    pub(super) servers: McpServers,
    pub(super) tickets: Arc<dyn KeyValueStore>,
    cache_for: Duration,
    tools: ToolLists,
}

/// The answer to a git credential helper. Not a textual type on purpose:
/// masking of responses would replace the token.
#[derive(Clone, PartialEq, Eq)]
pub struct GitCredentials(pub String);

impl GitCredentials {
    /// `Content-Type` of the answer, which must also say `Cache-Control: no-store`.
    pub const CONTENT_TYPE: &'static str = "application/x-git-credentials";
}

/// One agent's access to one server for one request.
pub struct McpSession {
    pub(super) upstream: Arc<Upstream>,
    pub(super) sender: Admitted,
    /// Where the agent reaches this server.
    pub(super) url: String,
    pub(super) grants: Arc<GrantAuthority>,
    pub(super) tickets: Arc<dyn KeyValueStore>,
    cache_for: Duration,
    tools: ToolLists,
}

impl McpBroker {
    /// `cache_for` is how long the tool list of a server is kept
    /// (`MCP_PROXY_TOOLS_CACHE_SECONDS`); `tickets` keeps announced uploads.
    pub fn new(gate: Gate, servers: McpServers, tickets: Arc<dyn KeyValueStore>, cache_for: Duration) -> Self {
        Self { gate, servers, tickets, cache_for, tools: Arc::default() }
    }

    pub(super) fn session(&self, upstream: Arc<Upstream>, sender: Admitted, url: String) -> McpSession {
        let (grants, tickets) = (Arc::clone(&self.gate.grants), Arc::clone(&self.tickets));
        McpSession { upstream, sender, url, grants, tickets, cache_for: self.cache_for, tools: Arc::clone(&self.tools) }
    }

    /// Check a request to `server`; answer its messages with
    /// [`crate::mcp::respond`] on the session.
    pub async fn admit(&self, server: &str, sender: &Sender<'_>) -> Result<McpSession> {
        let upstream = self.servers.get(server).filter(|u| u.server.brokered());
        let covers = |grant: &carrier_auth::grants::AgentGrant| upstream.is_some() && grant.mcp.contains_key(server);
        let url = sender.url.to_owned();
        let sender = self.gate.admit("mcp", server, sender, &covers, "server not granted").await?;
        let upstream = upstream.cloned().ok_or_else(|| Error::Forbidden(FORBIDDEN.into()))?;
        Ok(self.session(upstream, sender, url))
    }

    /// `POST /mcp/proxy/<server>/git-credentials`: a token that can only read
    /// the contents of the repositories the step lists.
    ///
    /// A bare grant is never enough, even where unverified senders are let in
    /// otherwise: the caller must prove to be the agent the grant is bound to.
    pub async fn git_credentials(&self, server: &str, sender: &Sender<'_>) -> Result<GitCredentials> {
        let McpSession { upstream, sender, .. } = self.admit(server, sender).await?;
        let audit = Audit::new("git", server);
        let log = |outcome: &str| audit.log(Some(&sender), "read-token", outcome, None);
        let refuse = |outcome: &str, error: Error| {
            log(outcome);
            Err(error)
        };
        if sender.identity == UNVERIFIED {
            return refuse("denied: unverified sender", Error::Forbidden(FORBIDDEN.into()));
        }
        if !upstream.server.git_read_enabled() {
            return refuse("denied: git_read off", Error::NotFound("Not found".into()));
        }
        let options = sender.grant.mcp_opts.get(server).cloned().unwrap_or_default();
        let withheld = options.get("git_read") == Some(&Value::Bool(false));
        let readable = match options.get("permissions") {
            None | Some(Value::Null) => true,
            Some(limits) => matches!(limits["contents"].as_str(), Some("read" | "write")),
        };
        if withheld || !readable {
            let error = Error::Forbidden("Read-only git access is not granted to this agent".into());
            return refuse("denied: git_read not granted", error);
        }
        let repositories = options.get("repositories").map(string_list).unwrap_or_default();
        if repositories.is_empty() {
            let error = Error::Forbidden("This step lists no github_repositories".into());
            return refuse("denied: no repositories", error);
        }
        let permissions = Permissions::from([("contents".to_owned(), "read".to_owned())]);
        let token = async { upstream.github()?.installation_token(&repositories, &permissions).await };
        match token.await {
            Ok(token) => {
                log("ok");
                Ok(GitCredentials(format!("username=x-access-token\npassword={token}\n")))
            }
            Err(error) => {
                tracing::warn!(server, %error, "minting a git token failed");
                match error {
                    // The agent knows this list: it is the step's own.
                    Error::Forbidden(why) if why.starts_with(NO_ACCESS) => refuse("error", Error::Forbidden(why)),
                    _ => refuse("error", Error::Upstream("Could not mint a GitHub token".into())),
                }
            }
        }
    }
}

impl McpSession {
    fn allowed(&self, tool: &str) -> bool {
        let server = &self.upstream.server;
        let ceiling = server.allowed_tools.as_ref();
        ceiling.is_none_or(|globs| globs.iter().any(|glob| glob_match(glob, tool)))
            && self.sender.grant.tool_allowed(&server.name, tool)
    }

    /// The limits the grant puts on the installation token.
    fn narrowing(&self) -> Result<Narrowing> {
        let Some(options) = self.sender.grant.mcp_opts.get(&self.upstream.server.name) else {
            return Ok(Narrowing::default());
        };
        let permissions = match options.get("permissions") {
            None | Some(Value::Null) => Permissions::new(),
            Some(Value::Object(limits)) if !limits.is_empty() => {
                limits.iter().map(|(name, level)| (name.clone(), text(level))).collect()
            }
            // "No limit" must not be what is left of an unreadable one.
            Some(_) => return Err(Error::Forbidden("this grant leaves no GitHub permission".into())),
        };
        let repositories = options.get("repositories").map(string_list).unwrap_or_default();
        Ok(Narrowing { repositories, permissions })
    }

    /// Why no agent may make this call with carrier's App, whatever its grant.
    async fn refusal(&self, tool: &str, arguments: &Object) -> Result<Option<String>> {
        if self.upstream.server.auth != McpAuth::GithubApp || self.is_own(tool) {
            return Ok(None);
        }
        let is_read_only = !is_known(tool) && {
            let says_so = |found: &Value| found["name"] == tool && found["annotations"]["readOnlyHint"] == true;
            self.list_tools().await?.iter().any(says_so)
        };
        match refusal(self.upstream.github()?, tool, arguments, is_read_only).await {
            Err(error) if Self::is_for_the_agent(&error) => Ok(Some(error.to_string())),
            answer => answer,
        }
    }

    /// Whether carrier itself answers calls of the tool.
    fn is_own(&self, tool: &str) -> bool {
        self.upstream.server.auth == McpAuth::GithubApp && OWN_TOOLS.contains(&tool)
    }

    /// The limits for one of [`OWN_TOOLS`], when this agent has it: its grant
    /// must allow the tool and either let it read checks or, for the tools that
    /// write, name the repositories and let it write to them.
    pub(super) fn own_limits(&self, tool: &str) -> Option<Narrowing> {
        if !self.is_own(tool) || !self.allowed(tool) {
            return None;
        }
        let limits = self.narrowing().ok()?;
        let access = own_access(&self.upstream, &limits).ok()?;
        let has_it = if tool == CheckLogsTool::NAME { access.can_read("checks") } else { access.can_write() };
        has_it.then_some(limits)
    }

    /// The App the step's author named for merges with workflow files.
    pub(super) fn fallback_app(&self) -> Option<&str> {
        self.sender.grant.mcp_opts.get(&self.upstream.server.name)?.get("fallback_app")?.as_str()
    }

    /// The workflow of that author. Grants of an older carrier only know its id.
    pub(super) fn workflow(&self) -> WorkflowRef {
        let grant = &self.sender.grant;
        let named = grant.mcp_opts.get(&self.upstream.server.name).and_then(|options| options.get("fallback_app_for"));
        let unproven = || WorkflowRef { id: grant.workflow_id.clone(), created_at: None, readonly: false };
        named.and_then(|named| WorkflowRef::deserialize(named).ok()).unwrap_or_else(unproven)
    }

    /// The answer, and the App that wrote instead of the agent's token.
    async fn call_own(&self, tool: &str, limits: &Narrowing, arguments: Object) -> Result<(Value, Option<String>)> {
        let workflow = self.workflow();
        let (fallback_app, workflow) = (self.fallback_app(), Some(&workflow));
        let access = AgentAccess { fallback_app, workflow, ..own_access(&self.upstream, limits)? };
        let answer = match tool {
            UploadTool::NAME => match UploadTool(access).plan(arguments).await {
                Ok(plan) => self.announce(Announced::Files(plan)).await,
                Err(error) => Err(error),
            },
            CheckLogsTool::NAME => CheckLogsTool(access).call(arguments).await,
            _ => match ResolveTool(access).call(arguments).await {
                Ok(Called::Answer(answer)) => Ok(answer),
                Ok(Called::Waits(plan)) => self.announce(Announced::Merge(plan)).await,
                Err(error) => Err(error),
            },
        };
        match answer {
            Ok(answer) => {
                let app = answer["app"].as_str().map(str::to_owned);
                Ok((json!({"content": [{"type": "text", "text": answer.to_string()}], "isError": false}), app))
            }
            Err(error) if Self::is_for_the_agent(&error) => Ok((failed_call(&error.to_string()), None)),
            Err(error) => Err(error),
        }
    }

    /// Whether the agent can do something about it.
    pub(super) fn is_for_the_agent(error: &Error) -> bool {
        matches!(error, Error::Invalid(_) | Error::Forbidden(_) | Error::Conflict(_) | Error::NotFound(_))
    }
}

pub(super) fn own_access<'a>(upstream: &'a Upstream, limits: &'a Narrowing) -> Result<AgentAccess<'a>> {
    let Narrowing { repositories, permissions } = limits;
    Ok(AgentAccess { github: upstream.github()?, repositories, permissions, fallback_app: None, workflow: None })
}

#[async_trait]
impl McpService for McpSession {
    fn name(&self) -> &str {
        "carrier-mcp-proxy"
    }

    async fn list_tools(&self) -> Result<Vec<Value>> {
        let name = &self.upstream.server.name;
        // Held while loading: agents that start together ask once.
        let mut cache = self.tools.lock().await;
        let tools = match cache.get(name).filter(|(_, until)| Instant::now() < *until) {
            Some((tools, _)) => tools.clone(),
            None => {
                let tools = self.upstream.list_tools(&self.narrowing()?).await.map_err(|error| {
                    tracing::warn!(server = name, %error, "listing tools for an agent failed");
                    Error::Upstream("upstream MCP call failed".into())
                })?;
                cache.insert(name.clone(), (tools.clone(), Instant::now() + self.cache_for));
                tools
            }
        };
        drop(cache);
        let upstream = tools.into_iter().filter(|tool| {
            let name = text(&tool["name"]);
            !self.is_own(&name) && self.allowed(&name)
        });
        let own = [
            (ResolveTool::NAME, ResolveTool::description()),
            (UploadTool::NAME, UploadTool::description()),
            (CheckLogsTool::NAME, CheckLogsTool::description()),
        ];
        let own = own.into_iter().filter(|(name, _)| self.own_limits(name).is_some()).map(|(_, tool)| tool);
        Ok(upstream.chain(own).collect())
    }

    async fn call_tool(&self, tool: &str, arguments: Object) -> Result<Value> {
        let audit = Audit::new("mcp", &self.upstream.server.name);
        let log = |outcome: &str| audit.log(Some(&self.sender), tool, outcome, None);
        if !self.allowed(tool) {
            log("denied");
            return Ok(failed_call(&format!("tool '{tool}' is not granted to this agent")));
        }
        match self.refusal(tool, &arguments).await {
            Ok(None) => {}
            Ok(Some(why)) => {
                log("denied");
                return Ok(failed_call(&why));
            }
            Err(error) => {
                log("error");
                tracing::warn!(server = self.upstream.server.name, tool, %error, "a tool call could not be checked");
                return Err(Error::Upstream("upstream MCP call failed".into()));
            }
        }
        let called = async {
            if !self.is_own(tool) {
                return Ok((self.upstream.call_tool(tool, &arguments, &self.narrowing()?).await?, None));
            }
            match self.own_limits(tool) {
                Some(limits) => self.call_own(tool, &limits, arguments).await,
                None if tool == CheckLogsTool::NAME => Ok((failed_call("this tool needs checks: read"), None)),
                None => Ok((failed_call("this tool needs github_repositories and contents: write"), None)),
            }
        };
        match called.await {
            Ok((result, Some(app))) => {
                tracing::info!("broker_audit {}", audit.record_as(&app, &self.sender, tool, "ok"));
                Ok(result)
            }
            Ok((result, None)) => {
                log(if result["isError"] == true { "error" } else { "ok" });
                Ok(result)
            }
            Err(error) => {
                log("error");
                // Its text may show what the agent must not see.
                tracing::warn!(server = self.upstream.server.name, tool, %error, "a tool call for an agent failed");
                Err(Error::Upstream("upstream MCP call failed".into()))
            }
        }
    }
}
