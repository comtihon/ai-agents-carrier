//! Data sources, and the operations a specification of an API brings.

use carrier_core::model::Permission;
use carrier_core::{json, Value};
use carrier_datasources::model::{DataSourceDefinition, OperationDefinition, SourceKind};
use carrier_datasources::service::{CreateSource, UpdateSource};
use carrier_datasources::{ImportedOperation, SpecKind, Specification};
use carrier_expr::python_str;
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::resolve::or;
use super::tool::{parsed, say, worded, Ctx, Nothing, Outcome, Stop, Tool};
use crate::plugins::python_json::dumps_unicode;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_datasources", Permission::Read, list),
        Tool::new("get_datasource", Permission::Read, get),
        Tool::new("create_datasource", Permission::Admin, create),
        Tool::new("update_datasource", Permission::Admin, update),
        Tool::new("delete_datasource", Permission::Delete, delete),
        Tool::new("import_datasource_schema", Permission::Write, import),
        Tool::new("create_datasource_from_schema", Permission::Admin, create_from_schema),
        Tool::new("add_datasource_operations_from_schema", Permission::Admin, extend),
    ]
}

/// The source `query` means; the answer lists candidates when it is unclear.
pub async fn resolve(ctx: &Ctx, query: &str) -> Outcome<DataSourceDefinition> {
    worded(ctx.app.sources.resolve(&ctx.caller, query).await, |why| why)
}

/// `text`, an argument called `name`, as what it describes.
fn typed<T: DeserializeOwned>(name: &str, text: &str) -> Outcome<T> {
    serde_path_to_error::deserialize(parsed(name, text)?)
        .map_err(|error| Stop::Say(format!("Invalid {name}: {}: {}", error.path(), error.inner())))
}

fn operations(text: &str) -> Outcome<Vec<OperationDefinition>> {
    if !parsed("operations_json", text)?.is_array() {
        return say("operations_json must be a JSON array.");
    }
    typed("operations_json", text)
}

fn auth(text: &str) -> Outcome<Option<Value>> {
    if text.is_empty() {
        Ok(None)
    } else {
        parsed("auth_json", text).map(Some)
    }
}

fn kind(text: &str) -> Outcome<SourceKind> {
    serde_json::from_value(json!(text))
        .map_err(|_| Stop::Say(format!("Unknown kind '{text}'; expected http, graphql or bigquery.")))
}

fn names(operations: &[OperationDefinition]) -> String {
    operations.iter().map(|op| op.name.as_str()).collect::<Vec<_>>().join(", ")
}

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let sources = ctx.app.sources.scoped().list(&ctx.caller).await?;
    if sources.is_empty() {
        return say("No data sources found.");
    }
    let line = |source: &DataSourceDefinition| {
        format!(
            "- **{}** ({}, {}): {} — operations: {}",
            source.id,
            or(&source.name, &source.id),
            source.kind.as_str(),
            or(source.description.as_deref().unwrap_or_default(), "(no description)"),
            or(&names(&source.operations), "(no operations)"),
        )
    };
    Ok(sources.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Which {
    source_id: String,
}

/// Characters of a GraphQL document that are shown.
const QUERY_CHARS: usize = 200;

/// Everything an update has to send back, since it replaces the whole list.
fn shape(op: &OperationDefinition) -> String {
    let query = op.query.as_ref().map(|query| match query.char_indices().nth(QUERY_CHARS) {
        Some((at, _)) => format!("{}…", &query[..at]),
        None => query.clone(),
    });
    let param = |p: &carrier_datasources::model::ParamSpec| {
        let full = json!(p);
        json!({ "name": full["name"], "type": full["type"], "required": full["required"] })
    };
    let mut shape = json!({
        "name": op.name,
        "method": op.method,
        "description": op.description,
        "path": op.path,
        "query": query,
        "variables": op.variables,
        "query_params": op.query_params,
        "params": op.params.iter().map(param).collect::<Vec<_>>(),
        "destructive": op.destructive,
        "mapping": op.mapping,
        "paginate": op.paginate,
        "retries": op.retries,
    });
    if let Some(fields) = shape.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    dumps_unicode(&shape)
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    let source = resolve(&ctx, &args.source_id).await?;
    let auth = json!(source.auth);
    let mut lines = vec![
        format!("Data source: {}", source.id),
        format!("Name: {}", or(&source.name, "(unnamed)")),
        format!("Kind: {}", source.kind.as_str()),
        format!("Base URL: {}", or(&source.base_url, "(unset)")),
        format!("Auth: {} (secret values not shown)", auth["type"].as_str().unwrap_or("none")),
        format!("Timeout: {}s, retries: {}", python_str(&json!(source.timeout_seconds)), source.retries.attempts),
        format!("Operations ({}):", source.operations.len()),
    ];
    lines.extend(source.operations.iter().map(|op| format!("  {}", shape(op))));
    Ok(lines.join("\n"))
}

async fn is_taken(ctx: &Ctx, id: &str) -> Outcome<bool> {
    Ok(ctx.app.sources.scoped().find(&ctx.caller, id).await?.is_some())
}

#[derive(Deserialize)]
struct Create {
    source_id: String,
    name: String,
    base_url: String,
    operations_json: String,
    description: String,
    kind: String,
    auth_json: String,
}

/// A new source with the values the tools take; the rest is default.
pub fn request(
    id: &str,
    kind: &str,
    base_url: &str,
    operations: Vec<OperationDefinition>,
    auth: Option<Value>,
) -> Outcome<CreateSource> {
    self::kind(kind)?;
    let body = json!({ "id": id, "kind": kind, "base_url": base_url, "auth": auth });
    let mut body: CreateSource =
        serde_json::from_value(body).map_err(|error| Stop::Say(format!("Invalid data source definition: {error}")))?;
    body.operations = operations;
    Ok(body)
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    let id = &args.source_id;
    let operations = operations(&args.operations_json)?;
    let mut body = request(id, &args.kind, &args.base_url, operations, auth(&args.auth_json)?)?;
    if is_taken(&ctx, id).await? {
        return say(format!("Data source '{id}' already exists. Use update_datasource to modify it."));
    }
    body.name = args.name;
    body.description = Some(args.description);
    let count = body.operations.len();
    ctx.app.sources.create(&ctx.caller, body).await?;
    Ok(format!("Data source '{id}' created with {count} operation(s)."))
}

#[derive(Deserialize)]
struct Update {
    source_id: String,
    name: Option<String>,
    description: Option<String>,
    base_url: Option<String>,
    operations_json: String,
    auth_json: String,
    pubsub_json: String,
}

/// What is left out stays as stored.
async fn update(ctx: Ctx, args: Update) -> Outcome {
    let id = resolve(&ctx, &args.source_id).await?.id;
    let given = |text: &str| !text.is_empty();
    let body = UpdateSource {
        name: args.name,
        description: args.description,
        base_url: args.base_url,
        operations: given(&args.operations_json).then(|| operations(&args.operations_json)).transpose()?,
        auth: auth(&args.auth_json)?,
        pubsub: match given(&args.pubsub_json) {
            true if !parsed("pubsub_json", &args.pubsub_json)?.is_object() => {
                return say("pubsub_json must be a JSON object.")
            }
            true => Some(typed("pubsub_json", &args.pubsub_json)?),
            false => None,
        },
        ..UpdateSource::default()
    };
    ctx.app.sources.update(&ctx.caller, &id, body).await?;
    Ok(format!("Data source '{id}' updated."))
}

async fn delete(ctx: Ctx, args: Which) -> Outcome {
    let id = resolve(&ctx, &args.source_id).await?.id;
    ctx.app.sources.delete(&ctx.caller, &id).await?;
    Ok(format!("Data source '{id}' deleted."))
}

async fn specification(ctx: &Ctx, url: &str, kind: &str, auth_json: &str) -> Outcome<Specification> {
    let kind = if kind == "graphql" { SourceKind::Graphql } else { SourceKind::Http };
    let auth = auth(auth_json)?;
    ctx.app
        .sources
        .fetch_schema(url, kind, auth.as_ref())
        .await
        .map_err(|error| Stop::Say(format!("Could not import the schema: {error}")))
}

fn kind_name(kind: SpecKind) -> &'static str {
    match kind {
        SpecKind::Openapi => "openapi",
        SpecKind::Graphql => "graphql",
    }
}

fn imported_line(op: &ImportedOperation) -> String {
    const TARGET_CHARS: usize = 90;
    let query = || op.query.iter().flat_map(|query| query.chars()).take(TARGET_CHARS).collect();
    let target: String = op.path.clone().filter(|path| !path.is_empty()).unwrap_or_else(query);
    let param = |p: &carrier_datasources::model::ParamSpec| format!("{}{}", p.name, if p.required { "" } else { "?" });
    let params: Vec<String> = op.params.iter().map(param).collect();
    let params = if params.is_empty() { String::new() } else { format!(" params: {}", params.join(", ")) };
    let summary = match op.summary.trim() {
        "" => String::new(),
        summary => format!(" — {summary}"),
    };
    format!("- {} [{}] {target}{params}{summary}", op.name, op.method)
}

#[derive(Deserialize)]
struct Import {
    schema_url: String,
    kind: String,
    auth_json: String,
}

/// Names only: the operations are copied by code, never retyped by a model.
async fn import(ctx: Ctx, args: Import) -> Outcome {
    let found = specification(&ctx, &args.schema_url, &args.kind, &args.auth_json).await?;
    let mut lines = vec![
        format!("Schema: {} ({})", found.source, kind_name(found.kind)),
        format!("Declared base URL: {}", or(found.base_url.as_deref().unwrap_or_default(), "(none declared)")),
        format!("Operations: {}", found.operations.len()),
    ];
    lines.extend(found.operations.iter().map(imported_line));
    Ok(lines.join("\n"))
}

/// The operations named in `wanted`, separated by commas.
fn selected(found: &Specification, wanted: &str) -> Outcome<Vec<OperationDefinition>> {
    let wanted: Vec<&str> = wanted.split(',').map(str::trim).filter(|name| !name.is_empty()).collect();
    if wanted.is_empty() {
        return say(
            "operation_names is required — call import_datasource_schema first and pass a comma-separated subset of \
             the names it lists.",
        );
    }
    Ok(found.select(&wanted)?.into_iter().map(ImportedOperation::definition).collect())
}

#[derive(Deserialize)]
struct CreateFromSchema {
    source_id: String,
    name: String,
    schema_url: String,
    operation_names: String,
    base_url: String,
    description: String,
    kind: String,
    auth_json: String,
}

async fn create_from_schema(ctx: Ctx, args: CreateFromSchema) -> Outcome {
    let id = &args.source_id;
    if is_taken(&ctx, id).await? {
        return say(format!(
            "Data source '{id}' already exists. Use add_datasource_operations_from_schema to extend it."
        ));
    }
    let found = specification(&ctx, &args.schema_url, &args.kind, &args.auth_json).await?;
    let operations = selected(&found, &args.operation_names)?;
    let base_url = or(args.base_url.trim(), found.base_url.as_deref().unwrap_or_default());
    if base_url.is_empty() {
        return say("No base URL: the specification declares none, so pass base_url explicitly.");
    }
    let kind = if found.kind == SpecKind::Graphql { "graphql" } else { "http" };
    let (count, listed) = (operations.len(), names(&operations));
    let mut body = request(id, kind, base_url, operations, auth(&args.auth_json)?)?;
    body.name = args.name;
    body.description = Some(args.description);
    ctx.app.sources.create(&ctx.caller, body).await?;
    Ok(format!("Data source '{id}' created from {} with {count} operation(s): {listed}", found.source))
}

#[derive(Deserialize)]
struct Extend {
    source_id: String,
    schema_url: String,
    operation_names: String,
    kind: String,
    auth_json: String,
}

async fn extend(ctx: Ctx, args: Extend) -> Outcome {
    let id = resolve(&ctx, &args.source_id).await?.id;
    let found = specification(&ctx, &args.schema_url, &args.kind, &args.auth_json).await?;
    let operations = selected(&found, &args.operation_names)?;
    let done = ctx.app.sources.extend(&ctx.caller, &id, operations).await?;
    let skipped = done.skipped.join(", ");
    if done.added.is_empty() {
        return say(format!("Nothing to add — already present: {skipped}"));
    }
    let note = if skipped.is_empty() { String::new() } else { format!(" (skipped, already present: {skipped})") };
    Ok(format!("Added {} operation(s) to '{id}': {}{note}", done.added.len(), done.added.join(", ")))
}
