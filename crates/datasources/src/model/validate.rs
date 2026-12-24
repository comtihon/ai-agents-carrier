use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{Error, Result};

use super::{DataSourceDefinition, OperationDefinition, PageLocation, PaginateType, SourceKind};
use crate::template::{references, PARAMS};

fn refuse<T>(message: String) -> Result<T> {
    Err(Error::Invalid(message))
}

fn joined<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    names.into_iter().collect::<Vec<_>>().join(", ")
}

/// Refuse a pagination block that cannot work. At run time the mistake would
/// be silent: an API ignores an argument literally named `pagination.skip` and
/// answers every page with the first one.
fn validate_paginate(source: &DataSourceDefinition, op: &OperationDefinition) -> Result<()> {
    let Some(paginate) = &op.paginate else { return Ok(()) };
    let place = source.page_location(op, paginate);
    if place == PageLocation::Query {
        for (field, value) in [("param", Some(&paginate.param)), ("size_param", paginate.size_param.as_ref())] {
            if let Some(value) = value.filter(|v| v.contains('.')) {
                return refuse(format!(
                    "Operation '{}': paginate.{field} '{value}' is a nested path, but this operation's pagination \
                     goes in the query string, where nesting has no meaning. Use a flat name, or set \
                     paginate.location to 'body'.",
                    op.name
                ));
            }
        }
    }
    if paginate.kind == PaginateType::Cursor && paginate.cursor_path.as_deref().is_none_or(str::is_empty) {
        return refuse(format!(
            "Operation '{}': paginate.type is 'cursor' but no cursor_path is set, so there is nothing to read the \
             next cursor from — the walk would stop after one page.",
            op.name
        ));
    }
    if source.kind == SourceKind::Graphql && place == PageLocation::Query {
        return refuse(format!(
            "Operation '{}': a GraphQL operation's pagination goes in its variables; 'query' is not a place it can go.",
            op.name
        ));
    }
    Ok(())
}

/// Refuse operations whose references cannot be resolved: duplicate names,
/// unknown parameters or operations, self-references and cycles.
pub fn validate_operations(source: &DataSourceDefinition) -> Result<()> {
    source.operations.iter().try_for_each(|op| validate_paginate(source, op))?;

    let mut known = BTreeSet::new();
    let duplicates: BTreeSet<&str> =
        source.operations.iter().map(|op| op.name.as_str()).filter(|name| !known.insert(*name)).collect();
    if !duplicates.is_empty() {
        return refuse(format!("Duplicate operation name(s): {}", joined(duplicates)));
    }

    let mut pending: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for op in &source.operations {
        let mut upstream = BTreeSet::new();
        for reference in references(op) {
            if reference.head == PARAMS {
                if !op.params.iter().any(|p| reference.uses_param(&p.name)) {
                    let param = reference.path.split(['.', '[']).next().unwrap_or_default();
                    return refuse(format!("Operation '{}' references unknown param '{param}'", op.name));
                }
            } else if reference.head == op.name {
                return refuse(format!("Operation '{}' references itself", op.name));
            } else if let Some(name) = known.get(reference.head.as_str()) {
                upstream.insert(*name);
            } else {
                return refuse(format!("Operation '{}' references unknown operation '{}'", op.name, reference.head));
            }
        }
        pending.insert(&op.name, upstream);
    }

    // Remove resolvable operations until nothing moves; the rest is a cycle.
    loop {
        let ready: BTreeSet<&str> = pending.iter().filter(|(_, up)| up.is_empty()).map(|(name, _)| *name).collect();
        if ready.is_empty() {
            break;
        }
        pending.retain(|name, _| !ready.contains(name));
        pending.values_mut().for_each(|up| up.retain(|name| !ready.contains(name)));
    }
    if pending.is_empty() {
        return Ok(());
    }
    refuse(format!("Cyclic operation dependencies: {}", joined(pending.into_keys())))
}

#[cfg(test)]
mod tests {
    use carrier_core::{json, Value};

    use super::*;

    fn check(kind: &str, operations: Value) -> Result<(), String> {
        let source: DataSourceDefinition =
            serde_json::from_value(json!({"id": "s", "kind": kind, "operations": operations})).unwrap();
        validate_operations(&source).map_err(|e| e.to_string())
    }

    #[test]
    fn unresolvable_operations_are_refused_by_name() {
        for (operations, expected) in [
            (
                json!([{"name": "a", "path": "/{b.x}"}, {"name": "b", "path": "/{a.x}"}]),
                "Cyclic operation dependencies: a, b",
            ),
            (json!([{"name": "a", "path": "/{a.x}"}]), "Operation 'a' references itself"),
            (json!([{"name": "a", "path": "/{gone.x}"}]), "Operation 'a' references unknown operation 'gone'"),
            (json!([{"name": "a", "path": "/{params.x[0]}"}]), "Operation 'a' references unknown param 'x'"),
            (json!([{"name": "a"}, {"name": "a"}]), "Duplicate operation name(s): a"),
        ] {
            assert_eq!(check("http", operations), Err(expected.to_owned()));
        }
        assert_eq!(
            check(
                "http",
                json!([
                    {"name": "a", "path": "/{params.x.y}", "params": [{"name": "x"}]}, {"name": "b", "path": "/{a.id}"},
                    {"name": "c", "path": "/{a.id}/{b.id}"},
                ])
            ),
            Ok(())
        );
    }

    #[test]
    fn pagination_that_cannot_work_is_refused() {
        let op = |method: &str, paginate: Value| json!([{"name": "a", "method": method, "paginate": paginate}]);
        let nested = json!({"type": "offset", "param": "pagination.skip"});
        assert!(check("http", op("GET", nested.clone())).unwrap_err().contains("nested path"));
        assert_eq!(check("http", op("POST", nested.clone())), Ok(()));
        assert_eq!(check("graphql", op("POST", nested)), Ok(()));
        assert!(check("http", op("GET", json!({"type": "cursor", "param": "after"})))
            .unwrap_err()
            .contains("cursor_path"));
        let forced = json!({"type": "page", "param": "page", "location": "query"});
        assert!(check("graphql", op("POST", forced)).unwrap_err().contains("variables"));
    }
}
