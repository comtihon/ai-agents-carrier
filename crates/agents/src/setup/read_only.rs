//! Agents that may only read on git hosts, see [`SetupContext::github_read_only`].
//!
//! Nothing here trusts the agent: a token that can write is not handed out.
//! What carrier cannot limit, because it did not mint it, is withheld.
//!
//! [`SetupContext::github_read_only`]: super::SetupContext::github_read_only

use carrier_core::integrations::{McpAuth, McpIntegration, McpTransport};

use super::access::{PermissionLevel, Permissions};

/// What is left of "all the App has".
const READING: [&str; 7] = ["contents", "pull_requests", "issues", "checks", "statuses", "actions", "metadata"];
/// It has no level for reading.
const ONLY_WRITTEN: &str = "workflows";

/// How names that have to do with a git host are recognized: by what is in them,
/// or is one of their words. Rather one too many than a token that writes.
const GIT_HOSTS: [&str; 5] = ["github", "gitlab", "bitbucket", "gitea", "forgejo"];
const WORDS: [&str; 4] = ["git", "gh", "glab", "pat"];

/// The permissions `wanted` without the right to write; `None`: all there are.
pub(super) fn reading(wanted: Option<&Permissions>) -> Permissions {
    let read = |name: &str| (name.to_owned(), PermissionLevel::Read);
    match wanted {
        None => READING.into_iter().map(read).collect(),
        Some(wanted) => wanted.keys().filter(|name| *name != ONLY_WRITTEN).map(|name| read(name)).collect(),
    }
}

/// Whether a variable, a secret, a tool or a server is for a git host, by `name`.
pub(super) fn is_of_git_host(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let mut words = name.split(|c: char| !c.is_ascii_alphanumeric());
    GIT_HOSTS.iter().any(|host| name.contains(host)) || words.any(|word| WORDS.contains(&word))
}

/// Whether `server` reaches a git host with a credential that carrier cannot
/// limit to reading.
pub(super) fn may_write_unseen(server: &McpIntegration) -> bool {
    if server.auth == McpAuth::GithubApp {
        // A process is started once for everybody, without the limits of a grant.
        return server.transport == McpTransport::Stdio;
    }
    let addresses = [&server.url, &server.agent_url, &server.api_key_env].into_iter().flatten();
    let variables = server.env_from_config.iter().flat_map(|(variable, name)| [variable, name]);
    let names = std::iter::once(&server.name).chain(addresses).chain(variables).chain(server.env.keys());
    let mut names = names.chain(&server.command).chain(&server.args);
    names.any(|name| is_of_git_host(name))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    #[test]
    fn nothing_is_left_to_write_with() {
        let all = json!(reading(None));
        assert_eq!(
            (&all["contents"], &all["pull_requests"], all.get("workflows")),
            (&json!("read"), &json!("read"), None)
        );
        let wanted = json!({"contents": "write", "workflows": "write", "issues": "read"});
        let wanted: Permissions = serde_json::from_value(wanted).unwrap();
        assert_eq!(json!(reading(Some(&wanted))), json!({"contents": "read", "issues": "read"}));
    }

    #[test]
    fn servers_with_a_token_of_their_own_are_known_by_their_names() {
        let server = |fields| serde_json::from_value::<McpIntegration>(fields).unwrap();
        for (fields, expected) in [
            (json!({"name": "github", "url": "http://x/mcp", "auth": "github_app"}), false),
            (json!({"name": "code", "transport": "stdio", "command": "x", "auth": "github_app"}), true),
            (json!({"name": "github", "url": "http://x/mcp"}), true),
            (json!({"name": "code", "url": "https://gitlab.example.com/mcp"}), true),
            (json!({"name": "code", "url": "http://x/mcp", "api_key_env": "GH_TOKEN"}), true),
            (
                json!({"name": "code", "transport": "stdio", "command": "x", "env_from_config": {"T": "GITHUB_PAT"}}),
                true,
            ),
            (json!({"name": "code", "transport": "stdio", "command": "x", "env": {"GITEA_TOKEN": "t"}}), true),
            (json!({"name": "code", "transport": "stdio", "command": "npx", "args": ["server-github"]}), true),
            (json!({"name": "code", "url": "https://git.example.com/mcp"}), true),
            (json!({"name": "digits", "url": "https://path.example.com/mcp"}), false),
            (json!({"name": "tracker", "url": "http://x/mcp", "api_key_env": "TRACKER_KEY"}), false),
        ] {
            assert_eq!(may_write_unseen(&server(fields.clone())), expected, "{fields}");
        }
    }
}
