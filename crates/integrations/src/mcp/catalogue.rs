//! What the editor may offer: servers and their access levels. Never a URL,
//! a key or a token.

use carrier_core::{json, Value};
use serde::Serialize;

use super::servers::{McpAuth, McpServers, McpTransport};
use crate::github::GitHub;

/// Granted per operation by `datasource` add-ons, not as a whole.
const DATASOURCES: &str = "datasources";
/// Granted by `brain_access`.
const BRAIN: &str = "brain";
/// Offered when GitHub cannot be asked what the App has.
const PERMISSIONS: [&str; 9] =
    ["actions", "checks", "contents", "deployments", "issues", "metadata", "pull_requests", "statuses", "workflows"];

/// One server in the MCP picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    /// Its name.
    pub name: String,
    /// Whether it is switched on.
    pub enabled: bool,
    /// `streamable_http`, `sse` or `stdio`.
    pub transport: &'static str,
    /// Whether it has all it needs. A server without a token must declare
    /// `auth: none`, or it is reported as incomplete.
    pub configured: bool,
}

/// The servers of the MCP picker.
pub async fn candidates(servers: &McpServers) -> Vec<Candidate> {
    let mut found = Vec::new();
    for upstream in servers.all().iter().filter(|u| u.server.name != DATASOURCES) {
        let server = &upstream.server;
        let authenticated = match (&server.transport, &server.auth) {
            (McpTransport::Stdio { .. }, _) | (_, McpAuth::None) => true,
            (_, McpAuth::Bearer(key)) => upstream.key(key.as_ref()).await.is_ok_and(|k| k.is_some()),
            (_, McpAuth::GitHubApp) => match upstream.github() {
                Ok(github) => github.can_mint_tokens().await,
                Err(_) => false,
            },
        };
        found.push(Candidate {
            name: server.name.clone(),
            enabled: server.enabled,
            transport: server.transport_name(),
            configured: server.complete() && authenticated,
        });
    }
    found
}

/// `GET /integrations/mcp/access-presets`.
#[derive(Debug, Clone, Serialize)]
pub struct AccessCatalogue {
    /// Per server: how it is reached, its tool ceiling and its presets.
    pub integrations: Vec<Value>,
    /// Every preset there is.
    pub preset_names: [&'static str; 5],
    /// Levels of a custom permission.
    pub permission_levels: [&'static str; 2],
    /// Permissions a custom level may name; null without a GitHub App server.
    pub github_app_permissions: Option<Value>,
}

/// The access levels of every server. `github_presets` makes the presets of a
/// GitHub App server from its tool ceiling.
pub async fn access_catalogue(
    servers: &McpServers,
    github_presets: impl Fn(Option<&[String]>) -> Value,
    github: Option<&GitHub>,
) -> AccessCatalogue {
    let mut integrations = Vec::new();
    let mut has_github = false;
    for server in servers.all().iter().map(|u| &u.server).filter(|s| s.name != DATASOURCES && s.name != BRAIN) {
        let presets = if server.auth == McpAuth::GitHubApp {
            has_github = true;
            github_presets(server.allowed_tools.as_deref())
        } else {
            json!({"full": {"tools": null, "permissions": null, "git_read": false}})
        };
        integrations.push(json!({
            "name": server.name,
            "enabled": server.enabled,
            "auth": server.auth_name(),
            "transport": server.transport_name(),
            "brokered": server.brokered,
            "allowed_tools": server.allowed_tools,
            "git_read": server.offers_git(),
            "presets": presets,
        }));
    }
    let permissions = match github {
        Some(github) if has_github => github.granted_permissions(&[]).await.filter(|p| !p.is_empty()),
        _ => None,
    };
    let github_app_permissions = has_github.then(|| match permissions {
        Some(permissions) => {
            let names: Vec<_> = permissions.keys().collect();
            json!({"source": "installation", "permissions": permissions, "names": names})
        }
        None => json!({"source": "static", "permissions": null, "names": PERMISSIONS}),
    });
    AccessCatalogue {
        integrations,
        preset_names: ["full", "read_write", "read_only", "issues", "custom"],
        permission_levels: ["read", "write"],
        github_app_permissions,
    }
}
