//! What an agent that can read or write git repositories may do on GitHub.

use carrier_agents::ports::GitServer;
use carrier_agents::setup::access::AccessLimit;
use carrier_core::model::GitAccess;
use carrier_core::{json, Result};

use super::setups::TOOL_SERVER;

const READING: [&str; 6] = ["get_*", "list_*", "search_*", "*_read", "actions_get", "actions_list"];
/// Files, and nothing else: what a pull request is labelled, and who merges it,
/// is decided by the workflow.
const WRITING: [&str; 5] = ["push_files", "create_or_update_file", "delete_file", "upload_files", "merge_base_branch"];

/// The tool server for GitHub with the tools and permissions of `access`.
pub fn git_server(access: GitAccess) -> Result<GitServer> {
    let (writing, contents): (&[&str], _) = match access {
        GitAccess::Read => (&[], "read"),
        GitAccess::Write => (&WRITING, "write"),
    };
    let tools = [&READING[..], writing].concat();
    let access = json!({
        "tools": tools,
        "permissions": {
            "contents": contents, "pull_requests": "read", "issues": "read", "checks": "read", "statuses": "read",
            "actions": "read", "metadata": "read",
        },
    });
    Ok(GitServer { name: TOOL_SERVER.to_owned(), access: AccessLimit::parse(&access)? })
}

#[cfg(test)]
mod tests {
    use carrier_core::Value;

    use super::*;

    /// The agents shipped before name their access themselves.
    #[test]
    fn it_is_exactly_what_the_agents_shipped_before_have() {
        for (access, text) in [
            (GitAccess::Write, include_str!("../../packs/github/agents/github-coder.yaml")),
            (GitAccess::Read, include_str!("../../packs/github/agents/github-reviewer.yaml")),
        ] {
            let agent: Value = serde_norway::from_str(text).unwrap();
            let servers = agent["addons"][0]["servers"].as_object().unwrap();
            let git = git_server(access).unwrap();
            assert_eq!(servers.keys().collect::<Vec<_>>(), [&git.name]);
            assert_eq!(AccessLimit::parse(&servers[&git.name]).unwrap(), git.access);
        }
    }
}
