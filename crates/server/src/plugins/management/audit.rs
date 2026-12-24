//! One log line per tool call: who called what, and how it ended. Argument
//! values never appear, a definition or a query can carry a secret; their
//! names do.

use std::time::Instant;

use carrier_core::model::Caller;
use carrier_core::{json, Error, Object, Value};

use super::tool::{Ctx, Surface};

/// How the refusals of tools begin.
const REFUSALS: [&str; 3] = ["Not permitted:", "Refused:", "Operation not granted"];

pub struct Line {
    record: Value,
    begun: Instant,
}

impl Line {
    pub fn begin(ctx: &Ctx, tool: &str, arguments: &Object) -> Self {
        let server = match ctx.surface {
            Surface::Mcp => "management",
            Surface::Chat => "chat",
        };
        let mut names: Vec<&String> = arguments.keys().collect();
        names.sort();
        let mut record = json!({ "server": server, "tool": tool, "arg_keys": names });
        match &ctx.caller {
            Caller::User { subject, .. } => {
                record["caller"] = "user".into();
                record["user_id"] = json!(subject.id);
                record["email"] = json!(subject.email);
                record["team_id"] = json!(subject.team.as_ref().map(|(id, _)| id));
            }
            Caller::ApiKey { .. } => record["caller"] = "static_key".into(),
            Caller::System => record["caller"] = "unauthenticated".into(),
        }
        Self { record, begun: Instant::now() }
    }

    fn write(mut self, outcome: &str) {
        self.record["outcome"] = outcome.into();
        self.record["duration_ms"] = json!(self.begun.elapsed().as_millis());
        if let Value::Object(fields) = &mut self.record {
            fields.sort_keys();
        }
        tracing::info!("mcp_audit {}", self.record);
    }

    pub fn answered(self, text: &str) {
        let refused = REFUSALS.iter().any(|start| text.starts_with(start));
        self.write(if refused { "refused" } else { "ok" });
    }

    /// The kind of error only: its text may quote an argument.
    pub fn failed(mut self, error: &Error) {
        let kind = format!("{error:?}");
        self.record["error"] = kind.split('(').next().unwrap_or_default().into();
        self.write("error");
    }
}
