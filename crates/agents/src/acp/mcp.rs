//! MCP servers in the form `session/new` takes.

use carrier_core::integrations::McpTransport;
use carrier_core::{json, Value};

use crate::setup::IssuedServer;

fn pairs<'a>(env: impl IntoIterator<Item = (&'a String, &'a String)>) -> Value {
    env.into_iter().map(|(name, value)| json!({ "name": name, "value": value })).collect()
}

/// The servers as ACP describes them, and the names of those left out because
/// the agent has no such transport.
pub(super) fn session_servers(servers: &[IssuedServer], capabilities: &Value) -> (Vec<Value>, Vec<String>) {
    let offers = |kind: &str| capabilities["mcpCapabilities"][kind] == true;
    let (mut offered, mut dropped) = (Vec::new(), Vec::new());
    for server in servers {
        let kind = match server.transport {
            McpTransport::Stdio => {
                if let Some((command, args)) = server.command.split_first() {
                    offered.push(
                        json!({ "name": server.name, "command": command, "args": args, "env": pairs(&server.env) }),
                    );
                }
                continue;
            }
            McpTransport::StreamableHttp => "http",
            McpTransport::Sse => "sse",
        };
        if !offers(kind) {
            dropped.push(server.name.clone());
            continue;
        }
        let bearer = server.token.iter().map(|t| json!({ "name": "Authorization", "value": format!("Bearer {t}") }));
        offered.push(
            json!({ "type": kind, "name": server.name, "url": server.url, "headers": bearer.collect::<Vec<_>>() }),
        );
    }
    (offered, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_form() {
        let server = |name: &str, transport| IssuedServer {
            name: name.into(),
            transport,
            url: "http://m".into(),
            command: Vec::new(),
            env: [("K".to_owned(), "v".to_owned())].into(),
            token: None,
        };
        let servers = [
            IssuedServer { token: Some("t".into()), ..server("web", McpTransport::StreamableHttp) },
            server("events", McpTransport::Sse),
            IssuedServer {
                command: vec!["npx".into(), "-y".into(), "x".into()],
                ..server("local", McpTransport::Stdio)
            },
            server("broken", McpTransport::Stdio),
        ];
        let (offered, dropped) = session_servers(&servers, &json!({"mcpCapabilities": {"http": true}}));
        assert_eq!(
            json!(offered),
            json!([
                {"type": "http", "name": "web", "url": "http://m", "headers": [{"name": "Authorization", "value": "Bearer t"}]},
                {"name": "local", "command": "npx", "args": ["-y", "x"], "env": [{"name": "K", "value": "v"}]},
            ])
        );
        assert_eq!(dropped, ["events"]);
    }
}
