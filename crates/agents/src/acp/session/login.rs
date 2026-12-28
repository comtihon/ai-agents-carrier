//! An agent whose account is not signed in on its machine.

use crate::acp::connection::AcpError;

/// ACP's "Authentication required".
const AUTH_REQUIRED: i64 = -32000;

/// Whether the agent says that it has no valid login.
pub(super) fn is_refused(error: &AcpError) -> bool {
    let AcpError::Method { message, code, data } = error else { return false };
    // The code is also used for other errors. The kind is what claude-agent-acp
    // reports when the provider refuses the login during a turn.
    (*code == Some(AUTH_REQUIRED) && message.to_ascii_lowercase().starts_with("authentication required"))
        || data["errorKind"] == "authentication_failed"
}

/// What to do about it, for whoever looks after the machine.
pub(super) fn signed_out(agent: &str, machine: &str) -> String {
    let (name, how) = match agent {
        "claude" => ("Claude", "Run `claude auth login`"),
        "codex" => ("Codex", "Run `codex login`"),
        other => (other, "Sign it in"),
    };
    format!("{name} is not signed in on machine '{machine}'. {how} there as the user that runs acp-web-proxy.")
}

#[cfg(test)]
mod tests {
    use carrier_core::{json, Value};

    use super::*;

    #[test]
    fn a_refused_login_is_told_from_other_errors() {
        let error = |code, message: &str, data| AcpError::Method { message: message.into(), code, data };
        for (error, refused) in [
            (error(Some(-32000), "Authentication required", Value::Null), true),
            (error(Some(-32000), "Authentication required: no subscriptions here", Value::Null), true),
            (error(Some(-32603), "Internal error: 401", json!({ "errorKind": "authentication_failed" })), true),
            (error(Some(-32000), "this machine is no longer connected to carrier", Value::Null), false),
            (error(Some(-32603), "Internal error", json!({ "errorKind": "rate_limit" })), false),
            (AcpError::Lost("Authentication required".into()), false),
        ] {
            assert_eq!(is_refused(&error), refused, "{error:?}");
        }
    }

    #[test]
    fn the_message_names_agent_and_machine() {
        assert_eq!(
            signed_out("claude", "airteam-box"),
            "Claude is not signed in on machine 'airteam-box'. Run `claude auth login` there as the user that runs \
             acp-web-proxy."
        );
        assert!(signed_out("gemini", "box").starts_with("gemini is not signed in on machine 'box'. Sign it in there"));
    }
}
