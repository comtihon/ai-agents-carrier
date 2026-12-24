//! State keys written straight to the run document while a step runs.
//!
//! The engine's checkpoint does not know them, so whoever writes the document
//! from a checkpoint has to carry them over: a commit of a parallel step would
//! erase them otherwise. A new key of this kind is added here and nowhere else.

macro_rules! live_keys {
    ($($(#[$doc:meta])* $name:ident = $key:literal,)+) => {
        $($(#[$doc])* pub const $name: &str = $key;)+

        /// Every key above. One that ends in `_` is a prefix; the step id follows.
        pub const ALL: &[&str] = &[$($name),+];
    };
}

live_keys! {
    /// Prefix: progress lines of an agent.
    AGENT_PROGRESS = "_agent_progress_",
    /// Prefix: where on a runner the step's files are.
    RUNNER_WORKSPACE = "_runner_workspace_",
    /// Prefix: what an agent stopped by a quota goes on from.
    QUOTA_CHECKPOINT = "_quota_checkpoint_",
    /// Prefix: tokens used so far.
    LIVE_TOKEN_USAGE = "_live_token_usage_",
    /// Prefix: how full the agent's context is.
    LIVE_CONTEXT_USAGE = "_live_context_usage_",
    /// Prefix: the step waits for a concurrency slot.
    QUEUE_WAIT = "_queue_wait_",
    /// Prefix: the step waits for a runner.
    RUNNER_WAIT = "_runner_wait_",
    /// Prefix: the step waits for a pool member.
    POOL_WAIT = "_pool_wait_",
    ACTIVE_TOOLS = "_active_tools",
    ACTIVE_MCP_SERVERS = "_active_mcp_servers",
    /// What a working agent asks a person.
    PENDING_QUESTION = "_pending_question",
    /// The person's reply, until the agent fetches it.
    PENDING_ANSWER = "_pending_answer",
}

/// Whether `key` is one of [`ALL`].
pub fn is_live(key: &str) -> bool {
    ALL.iter().any(|live| if live.ends_with('_') { key.starts_with(live) } else { key == *live })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_match_every_step_and_names_only_themselves() {
        for key in ["_agent_progress_code", "_pool_wait_a", "_pending_answer", "_active_tools"] {
            assert!(is_live(key), "{key}");
        }
        for key in ["_pending_answers", "agent_progress_x", "_conv_map", "x"] {
            assert!(!is_live(key), "{key}");
        }
    }
}
