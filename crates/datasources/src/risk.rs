//! What an operation can do to the system behind it.

use serde::Serialize;

use carrier_core::{Object, Value};

use crate::model::{DataSourceDefinition, OperationDefinition, SourceKind};

/// Whether a GraphQL document contains a mutation.
///
/// Reads the keyword that starts each top-level definition, so a field, an
/// argument value or a comment called "mutation" does not count.
fn has_mutation(document: &str) -> bool {
    let mut depth = 0usize;
    let mut at_definition = true;
    let mut rest = document;
    while let Some(c) = rest.chars().next() {
        if c == '#' {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if let Some(body) = rest.strip_prefix("\"\"\"") {
            rest = body.find("\"\"\"").map_or("", |end| &body[end + 3..]);
        } else if c == '"' {
            let mut escaped = false;
            let end = rest[1..].char_indices().find(|(_, c)| {
                let closes = *c == '"' && !escaped;
                escaped = *c == '\\' && !escaped;
                closes
            });
            rest = end.map_or("", |(at, _)| &rest[at + 2..]);
        } else if c.is_alphabetic() || c == '_' {
            let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
            if depth == 0 && at_definition {
                if rest[..end].eq_ignore_ascii_case("mutation") {
                    return true;
                }
                at_definition = false;
            }
            rest = &rest[end..];
        } else {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    at_definition = depth == 0;
                }
                _ => {}
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    false
}

fn judge(source: &DataSourceDefinition, op: &OperationDefinition, by_verb: fn(&str) -> bool) -> bool {
    if let Some(stated) = op.destructive {
        return stated;
    }
    match source.kind {
        // Only statements BigQuery itself calls a SELECT are ever run.
        SourceKind::Bigquery => false,
        SourceKind::Graphql => op.query.as_deref().is_some_and(has_mutation),
        SourceKind::Http | SourceKind::Pubsub => by_verb(&op.verb()),
    }
}

/// Whether the call needs an approval first.
pub fn is_destructive(source: &DataSourceDefinition, op: &OperationDefinition) -> bool {
    judge(source, op, |verb| verb == "DELETE")
}

/// Whether the call may change anything: the line a read-only grant draws. An
/// unknown verb counts as a write.
pub fn operation_writes(source: &DataSourceDefinition, op: &OperationDefinition) -> bool {
    judge(source, op, |verb| !matches!(verb, "GET" | "HEAD" | "OPTIONS"))
}

/// The worst any operation of the source can do: `read`, `write` or `delete`;
/// `unknown` without operations. An operation stated to be destructive counts
/// as `delete`.
pub fn risk_of(source: &DataSourceDefinition) -> &'static str {
    let level = |op: &OperationDefinition| match (source.kind, op.destructive) {
        (_, Some(true)) => 3,
        (_, Some(false)) => 1,
        (SourceKind::Http | SourceKind::Pubsub, None) if is_destructive(source, op) => 3,
        _ if operation_writes(source, op) => 2,
        _ => 1,
    };
    let worst = source.operations.iter().map(level).max().unwrap_or_default();
    ["unknown", "read", "write", "delete"][worst]
}

/// Decides the words an approver reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Delete,
    Write,
}

impl ChangeKind {
    pub(crate) fn of(op: &OperationDefinition) -> Self {
        if op.verb() == "DELETE" {
            Self::Delete
        } else {
            Self::Write
        }
    }
}

/// What a destructive call is about to do, found out without making it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DestructivePlan {
    pub affected_rows: u64,
    /// `METHOD url` lines, the first 20.
    pub targets: Vec<String>,
    /// Identifying values of what is affected, the first 20.
    pub sample: Vec<Value>,
    pub change_kind: ChangeKind,
    /// Labelled facts shown beside the operation.
    pub details: Object,
    /// Which rows, without their contents: safe to post in a channel.
    pub rows_label: String,
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn case(kind: &str, op: Value) -> (bool, bool) {
        let source = serde_json::from_value(json!({"id": "s", "kind": kind})).unwrap();
        let op = serde_json::from_value(op).unwrap();
        (is_destructive(&source, &op), operation_writes(&source, &op))
    }

    #[test]
    fn verbs_and_the_explicit_flag() {
        for (method, expected) in
            [("GET", (false, false)), ("delete", (true, true)), ("POST", (false, true)), ("PURGE", (false, true))]
        {
            assert_eq!(case("http", json!({"name": "a", "method": method})), expected, "{method}");
        }
        assert_eq!(case("http", json!({"name": "a", "method": "POST", "destructive": true})), (true, true));
        assert_eq!(case("http", json!({"name": "a", "method": "DELETE", "destructive": false})), (false, false));
        assert_eq!(case("bigquery", json!({"name": "a", "method": "DELETE"})), (false, false));
        assert_eq!(case("bigquery", json!({"name": "a", "destructive": true})), (true, true));
    }

    #[test]
    fn graphql_is_judged_by_its_document() {
        for (query, writes) in [
            ("query A { projects { id } }", false),
            ("{ projects { id } }", false),
            ("subscription { mutation { id } }", false),
            ("query mutation { a }", false),
            ("# mutation { x }\nquery { a }", false),
            ("query { a(note: \"mutation { x }\") }", false),
            ("query { a(note: \"\"\"\nmutation X { b }\"\"\") }", false),
            ("query { a(q: \"\\\" mutation { x }\") }", false),
            ("mutation { purge }", true),
            ("  mutation Del($id: ID!) { del(id: $id) { ok } }", true),
            ("query A { a } mutation B { b }", true),
            ("fragment F on T { id } mutation M { m { ...F } }", true),
            ("# note\nmutation M { m }", true),
        ] {
            let got = case("graphql", json!({"name": "a", "method": "POST", "query": query}));
            assert_eq!(got, (writes, writes), "{query}");
        }
        assert_eq!(case("graphql", json!({"name": "a", "method": "DELETE"})), (false, false));
    }
}
