//! Google Sheets: the source, and the bindings of named ranges of a sheet to
//! operations.

use carrier_core::model::Permission;
use carrier_core::{json, Error};
use carrier_datasources::model::{BindingKind, DataSourceDefinition, OperationDefinition, SheetBinding};
use carrier_datasources::service::{BindingPreview, PreviewInput, SheetProbeReply, SheetProbeRequest, WritePreview};
use carrier_datasources::PlanStatus;
use carrier_expr::python_str;
use serde::Deserialize;

use super::compute::tier_line;
use super::resolve::{or, text};
use super::sources;
use super::tool::{parsed, parsed_object, say, Ctx, Outcome, Stop, Tool};
use crate::plugins::python_json::dumps_unicode;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("resolve_google_file", Permission::Read, resolve_file),
        Tool::new("create_google_sheets_datasource", Permission::Write, create_source),
        Tool::new("probe_google_sheet", Permission::Read, probe),
        Tool::new("list_sheet_bindings", Permission::Read, list),
        Tool::new("get_sheet_binding", Permission::Read, get),
        Tool::new("save_sheet_binding", Permission::Write, save),
        Tool::new("delete_sheet_binding", Permission::Delete, delete),
        Tool::new("preview_sheet_binding", Permission::Read, preview),
    ]
}

/// The binding called `name`.
pub fn binding<'a>(source: &'a DataSourceDefinition, name: &str) -> Outcome<&'a SheetBinding> {
    source.binding(name).ok_or_else(|| Stop::Say(format!("Binding '{name}' not found on '{}'.", source.id)))
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "ref")]
    reference: String,
}

async fn resolve_file(ctx: Ctx, args: File) -> Outcome {
    let file = json!(ctx.app.sources.resolve_google_file(&args.reference).await);
    let field = |name| text(&file, name);
    if field("status") != "ok" {
        return say(format!("{}: {}", field("status"), field("error")));
    }
    Ok([
        format!("File id: {}", field("file_id")),
        format!("Name: {}", or(field("name"), "(untitled)")),
        format!("Type: {}", field("mime_type")),
        format!("Writable: {}", if file["can_edit"] == true { "yes" } else { "no (shared read-only)" }),
    ]
    .join("\n"))
}

#[derive(Deserialize)]
struct CreateSheets {
    source_id: String,
    name: String,
    description: String,
}

async fn create_source(ctx: Ctx, args: CreateSheets) -> Outcome {
    let sources = &ctx.app.sources;
    let template = sources.sheets_template();
    let address = text(&template, "service_account").to_owned();
    if address.is_empty() {
        return say(
            "Google auth is not configured on this backend — set GOOGLE_IMPERSONATE_SA to the service account \
             spreadsheets are shared with, then create the source.",
        );
    }
    let id = &args.source_id;
    if sources.scoped().find(&ctx.caller, id).await?.is_some() {
        return say(format!("Data source '{id}' already exists. Use update_datasource to modify it."));
    }
    let operations: Vec<OperationDefinition> = serde_json::from_value(template["operations"].clone())
        .map_err(|error| Error::Internal(format!("the Google Sheets template does not load: {error}")))?;
    let names: Vec<String> = operations.iter().map(|op| op.name.clone()).collect();
    let auth = Some(template["auth"].clone());
    let mut body = sources::request(id, text(&template, "kind"), text(&template, "base_url"), operations, auth)?;
    body.name = or(&args.name, text(&template, "name")).to_owned();
    body.description = Some(or(&args.description, text(&template, "description")).to_owned());
    sources.create(&ctx.caller, body).await?;
    Ok(format!(
        "Data source '{id}' created with {} operation(s): {}. Share each spreadsheet with {address} (Editor, for \
         writes) before calling it.",
        names.len(),
        names.join(", ")
    ))
}

#[derive(Deserialize)]
struct Probe {
    file_id: String,
    sheet: String,
    header_row: i64,
    source_id: String,
}

async fn probe(ctx: Ctx, args: Probe) -> Outcome {
    let source_id = sources::resolve(&ctx, &args.source_id).await?.id;
    let sheet = Some(args.sheet).filter(|sheet| !sheet.is_empty());
    let request = SheetProbeRequest { file_id: args.file_id, sheet, header_row: args.header_row, source_id };
    let probe = match ctx.app.sources.probe_sheet(&ctx.caller, &request).await? {
        SheetProbeReply::Ok { probe, .. } => probe,
        SheetProbeReply::Error { error } => return say(format!("Could not probe that spreadsheet: {error}")),
    };
    let shown = json!(probe);
    let tabs = shown["tabs"].as_array().into_iter().flatten();
    let tabs: Vec<String> =
        tabs.map(|tab| format!("{} ({})", text(tab, "title"), python_str(&tab["sheet_id"]))).collect();
    let ranges: Vec<&str> = probe.named_ranges.iter().map(|range| range.name.as_str()).collect();
    let mut lines = vec![
        format!("Spreadsheet: {}", request.file_id),
        format!("Tab: {} (sheet_id {})", probe.sheet, python_str(&json!(probe.sheet_id))),
        format!("Tabs: {}", tabs.join(", ")),
        format!("Named ranges: {}", or(&ranges.join(", "), "(none)")),
        format!("Header row: {}", probe.header_row),
        format!("Headers: {}", probe.headers.join(", ")),
        format!("Fingerprint: {}", probe.fingerprint),
        "Sample rows:".into(),
    ];
    lines.extend(probe.sample_rows.iter().map(|row| format!("  {}", dumps_unicode(&json!(row)))));
    Ok(lines.join("\n"))
}

/// `Orders / Sheet1`.
fn place(binding: &SheetBinding) -> String {
    let document = json!(binding.document);
    format!("{} / {}", or(text(&document, "name"), text(&document, "file_id")), text(&document, "sheet"))
}

#[derive(Deserialize)]
struct List {
    source_id: String,
}

async fn list(ctx: Ctx, args: List) -> Outcome {
    let source = sources::resolve(&ctx, &args.source_id).await?;
    if source.bindings.is_empty() {
        return say(format!("Data source '{}' has no bindings.", source.id));
    }
    let mut lines = vec![format!("Bindings on '{}' ({}):", source.id, source.bindings.len())];
    for binding in &source.bindings {
        let (kind, spec) = match binding.operation {
            BindingKind::Read => ("read", json!(binding.read)),
            BindingKind::Write => ("write", json!(binding.write)),
        };
        let mode = spec["mode"].as_str().map_or_else(|| "?".to_owned(), |mode| format!("mode {mode}"));
        let name = &binding.name;
        lines.push(format!("- **{name}** ({kind}, {mode}) on {} -> operation '{name}'", place(binding)));
        lines.push(format!("  {}", tier_line(binding)));
    }
    Ok(lines.join("\n"))
}

#[derive(Deserialize)]
struct Which {
    name: String,
    source_id: String,
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    let source = sources::resolve(&ctx, &args.source_id).await?;
    Ok(dumps_unicode(&json!(binding(&source, &args.name)?)))
}

#[derive(Deserialize)]
struct Save {
    binding_json: String,
    source_id: String,
}

async fn save(ctx: Ctx, args: Save) -> Outcome {
    let source = sources::resolve(&ctx, &args.source_id).await?;
    let raw = parsed("binding_json", &args.binding_json)?;
    if !raw.is_object() {
        return say("binding_json must be a JSON object describing one binding.");
    }
    let saved = match ctx.app.sources.put_binding(&ctx.caller, &source.id, &raw).await {
        Err(Error::Invalid(why)) => return say(format!("Invalid binding: {why}")),
        Err(Error::Conflict(why)) => return say(format!("{why}.")),
        saved => saved?,
    };
    let (id, name) = (&source.id, &saved.name);
    let verb = if source.binding(name).is_some() { "replaced" } else { "created" };
    let now = ctx.app.sources.scoped().get(&ctx.caller, id).await?;
    let params: Vec<&str> =
        now.operation(name).into_iter().flat_map(|op| &op.params).map(|param| param.name.as_str()).collect();
    let gate = match saved.operation {
        BindingKind::Write => " It is a write, so calls go through the approval gate.",
        BindingKind::Read => "",
    };
    Ok(format!(
        "Binding '{name}' {verb} on '{id}' and compiled into operation '{name}' (params: {}).{gate}",
        or(&params.join(", "), "none")
    ))
}

async fn delete(ctx: Ctx, args: Which) -> Outcome {
    let source = sources::resolve(&ctx, &args.source_id).await?;
    let name = &binding(&source, &args.name)?.name;
    ctx.app.sources.delete_binding(&ctx.caller, &source.id, name).await?;
    Ok(format!("Binding '{name}' and its operation deleted from '{}'.", source.id))
}

#[derive(Deserialize)]
struct Preview {
    name: String,
    state_json: String,
    source_id: String,
}

fn planned(binding: &SheetBinding, plan: &WritePreview) -> String {
    let name = &binding.name;
    if plan.status == PlanStatus::Skipped {
        return format!(
            "Binding '{name}' would write nothing: {}",
            plan.reason.as_deref().unwrap_or("no reason given")
        );
    }
    let row = plan.row_number.map_or_else(|| " (new row)".to_owned(), |row| format!(" row {row}"));
    let options = json!({ "input": plan.value_input_option, "blank": plan.blank_policy });
    let mut lines = vec![
        format!("Binding '{name}' would write to {}{row}", place(binding)),
        format!("valueInputOption {}, blank_policy {}", text(&options, "input"), text(&options, "blank")),
    ];
    lines.extend(plan.changes.iter().map(|change| format!("  {change}")));
    lines.push("Columns not listed above are not touched.".into());
    lines.join("\n")
}

/// Nothing is written.
async fn preview(ctx: Ctx, args: Preview) -> Outcome {
    const OUTPUT_CHARS: usize = 4000;
    let source = sources::resolve(&ctx, &args.source_id).await?;
    let binding = binding(&source, &args.name)?;
    let name = &binding.name;
    let state = parsed_object("state_json", &args.state_json)?.unwrap_or_default();
    let input = PreviewInput { state, ..PreviewInput::default() };
    Ok(match ctx.app.sources.preview_binding(&ctx.caller, &source.id, name, input).await? {
        BindingPreview::Read(read) => {
            let output: String = dumps_unicode(&read.output).chars().take(OUTPUT_CHARS).collect();
            format!("Binding '{name}' would return {} row(s):\n{output}", read.rows)
        }
        BindingPreview::Write(plan) => planned(binding, &plan),
        BindingPreview::Failed(failed) => format!("Binding '{name}' could not be previewed: {}", failed.error),
    })
}
