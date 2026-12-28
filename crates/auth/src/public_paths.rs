//! Requests that need no user token, because something else authenticates them.

use std::sync::OnceLock;

use regex::Regex;

/// Exact paths, any method.
const PATHS: &[&str] = &[
    // Probes; they report a status, never a URL or a key.
    "/health",
    "/ready",
    "/health/brain",
    "/health/sentry",
    // The bare forms of prefixes below.
    "/mcp/management",
    "/mcp/brain",
    "/mcp/datasources",
    // Signed by the sender (HMAC).
    "/api/v1/sentry/webhook",
    "/api/v1/integrations/github/events",
    "/api/v1/integrations/gbrain/wake",
    // Browser redirects from GitHub with a sealed, single-use state.
    "/api/v1/integrations/github/setup",
    "/api/v1/integrations/github/manifest/callback",
];

/// Prefixes, any method. "Internal" is no reason to be listed: the ingress
/// serves every path. Each ends in `/`, so no sibling path is covered.
const PREFIXES: &[&str] = &[
    // Signed by the sender (HMAC).
    "/api/v1/callbacks/slack/",
    "/api/v1/webhooks/",
    // Their own bearer checks: grants, or the management key or a user token.
    "/mcp/datasources/",
    "/mcp/management/",
    "/mcp/brain/",
    "/mcp/proxy/",
    "/llm-proxy/",
];

/// Method and path pattern.
const PATTERNS: &[(&str, &str)] = &[
    // Links in Slack messages: opening one in a browser sends no header.
    ("GET", r"/api/v1/callbacks/.*"),
    // Agents authenticate with a callback grant. `/agent/reply` is a user's.
    ("(?:GET|POST)", r"/api/v1/runs/[^/]+/agent/(?:output|question|input|progress)"),
    // A machine without a credential yet, or with its runner token.
    ("GET", r"/api/v1/acp/runners/(?:info|install\.md)"),
    ("POST", r"/api/v1/acp/runners/enrollments"),
    ("GET", r"/api/v1/acp/runners/enrollments/[^/]+/poll"),
    ("DELETE", r"/api/v1/acp/runners/self"),
    ("PUT", r"/api/v1/acp/runners/self/device-key"),
    // An app without a credential yet, or with its app token.
    ("POST", r"/api/v1/apps/connections(?:/redeem)?"),
    ("GET", r"/api/v1/apps/connections/[^/]+/poll"),
    ("(?:GET|DELETE)", r"/api/v1/apps/self"),
    ("POST", r"/api/v1/apps/self/(?:rotate|runs)"),
    ("(?:GET|DELETE)", r"/api/v1/apps/self/runs/[^/]+"),
    // The runner's WebSockets, whose upgrade carries its runner token.
    ("GET", r"/api/v1/acp/runners/connect(?:/connections/[^/]+)?"),
];

fn patterns() -> Option<&'static Regex> {
    static COMPILED: OnceLock<Option<Regex>> = OnceLock::new();
    let compile = || {
        let any: Vec<_> = PATTERNS.iter().map(|(method, path)| format!("{method} {path}")).collect();
        Regex::new(&format!("^(?:{})$", any.join("|"))).ok()
    };
    COMPILED.get_or_init(compile).as_ref()
}

/// Whether the handler of `method path` authenticates the request itself.
pub fn is_public(method: &str, path: &str) -> bool {
    PATHS.contains(&path)
        || PREFIXES.iter().any(|prefix| path.starts_with(prefix))
        || patterns().is_some_and(|p| p.is_match(&format!("{method} {path}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_requests_are_public() {
        assert!(patterns().is_some());
        for (method, path, public) in [
            ("GET", "/health", true),
            ("GET", "/healthz", false),
            ("GET", "/health/detail", false),
            ("GET", "/ready", true),
            ("POST", "/api/v1/callbacks/slack/interactive", true),
            ("POST", "/api/v1/callbacks/slackfoo/x", false),
            ("POST", "/api/v1/webhooks/my-workflow", true),
            ("POST", "/api/v1/webhooksfoo", false),
            ("POST", "/mcp/datasources", true),
            ("POST", "/mcp/datasourcesfoo", false),
            ("POST", "/mcp/management", true),
            ("POST", "/mcp/management/", true),
            ("POST", "/mcp/managementfoo", false),
            ("GET", "/mcp/proxy/github", true),
            ("POST", "/mcp/proxyfoo", false),
            ("POST", "/llm-proxy/anthropic/v1/messages", true),
            ("POST", "/llm-proxyfoo/x", false),
            ("GET", "/api/v1/callbacks/abc-123/approve", true),
            ("POST", "/api/v1/callbacks/abc-123/approve", false),
            ("PUT", "/api/v1/callbacks/abc-123/approve", false),
            ("DELETE", "/api/v1/callbacks/abc-123/reject", false),
            ("POST", "/api/v1/runs/abc-123/agent/output", true),
            ("GET", "/api/v1/runs/abc-123/agent/input", true),
            ("POST", "/api/v1/runs/abc-123/agent/progress", true),
            ("POST", "/api/v1/runs/abc-123/agent/reply", false),
            ("DELETE", "/api/v1/runs/abc-123/agent/output", false),
            ("POST", "/api/v1/runs/abc/agent/output/extra", false),
            ("POST", "/api/v1/runs/abc/agent/outputx", false),
            ("POST", "/api/v1/runs/abc/agent/output\n", false),
            ("POST", "/api/v1/runs/abc/agent", false),
            ("POST", "/api/v1/runs/a/b/agent/output", false),
            ("GET", "/api/v1/runs/abc-123", false),
            ("POST", "/api/v1/runs/abc-123/approve", false),
            ("DELETE", "/api/v1/runs/abc-123", false),
            ("POST", "/copilotkit", false),
            ("GET", "/api/v1/runs", false),
            ("PUT", "/api/v1/agents/researcher-fast", false),
            ("GET", "/api/v1/acp/runners/install.md", true),
            ("GET", "/api/v1/acp/runners", false),
            ("POST", "/api/v1/acp/runners/enrollments", true),
            ("GET", "/api/v1/acp/runners/enrollments/x/poll", true),
            ("POST", "/api/v1/acp/runners/enrollments/x/approve", false),
            ("DELETE", "/api/v1/acp/runners/self", true),
            ("DELETE", "/api/v1/acp/runners/other", false),
            ("POST", "/api/v1/apps/connections", true),
            ("POST", "/api/v1/apps/connections/redeem", true),
            ("GET", "/api/v1/apps/connections/x/poll", true),
            ("POST", "/api/v1/apps/connections/lookup", false),
            ("POST", "/api/v1/apps/connections/x/approve", false),
            ("POST", "/api/v1/apps/keys", false),
            ("GET", "/api/v1/apps", false),
            ("GET", "/api/v1/apps/self", true),
            ("PATCH", "/api/v1/apps/self", false),
            ("DELETE", "/api/v1/apps/immich-1", false),
            ("POST", "/api/v1/apps/self/runs", true),
            ("GET", "/api/v1/apps/self/runs/r1", true),
            ("POST", "/api/v1/apps/self/runs/r1", false),
            ("GET", "/api/v1/acp/runners/connect", true),
            ("GET", "/api/v1/acp/runners/connect/connections/abc", true),
            ("GET", "/api/v1/acp/runners/connections", false),
            ("POST", "/api/v1/acp/runners/connect", false),
        ] {
            assert_eq!(is_public(method, path), public, "{method} {path}");
        }
    }
}
