//! Files of a run: what it exported, and what its data sources returned.

use carrier_core::model::{Permission, Run};
use carrier_core::{json, Error};
use carrier_steps::artifacts::{ArtifactOrigin, DataArtifact};
use futures::TryStreamExt;
use serde::Deserialize;

use super::tool::{iso, say, spelled, worded, Ctx, Outcome, Stop, Tool};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_run_data", Permission::Read, list),
        Tool::new("get_run_data_artifact", Permission::Read, get),
        Tool::new("read_run_data_artifact", Permission::Read, read),
    ]
}

/// Most bytes one read returns. Meant for the context of a model: a larger
/// file is read in pages.
const READ_LIMIT: usize = 200_000;

async fn run(ctx: &Ctx, id: &str) -> Outcome<Run> {
    worded(ctx.app.runs.get(&ctx.caller, id).await, |_| format!("Run '{id}' not found."))
}

async fn artifact(ctx: &Ctx, run_id: &str, id: &str) -> Outcome<DataArtifact> {
    let run = run(ctx, run_id).await?;
    let found = ctx.app.artifacts.find(&run, id).await?;
    found.map_or_else(|| say(format!("No data artifact '{id}' for run '{run_id}'.")), Ok)
}

fn download_path(ctx: &Ctx, artifact: &DataArtifact) -> String {
    format!("{}/runs/{}/data/{}", ctx.app.settings.app.api_prefix, artifact.run_id, artifact.id)
}

fn source(artifact: &DataArtifact) -> String {
    format!("{}.{}", artifact.source_id, artifact.operation).trim_matches('.').to_owned()
}

/// A field as its JSON spells it.
fn word(value: impl serde::Serialize) -> String {
    json!(value).as_str().unwrap_or_default().to_owned()
}

#[derive(Deserialize)]
struct List {
    run_id: String,
    include_datasource: bool,
}

async fn list(ctx: Ctx, args: List) -> Outcome {
    let run = run(&ctx, &args.run_id).await?;
    let listed = ctx.app.artifacts.list(&run, args.include_datasource).await?;
    if listed.is_empty() {
        let hint = if args.include_datasource {
            ""
        } else {
            " Pass include_datasource=true to list the raw data source results this run fetched as well."
        };
        return say(format!(
            "Run '{}' has no downloadable data. Either it ran no `data` step, or every selection that step declared \
             resolved to nothing.{hint}",
            args.run_id
        ));
    }
    let line = |a: &DataArtifact| {
        let what = if word(a.shape) == "list" { format!("{} item(s)", a.items) } else { "1 document".into() };
        let source = source(a);
        let via = if source.is_empty() { source } else { format!(" via {source}") };
        // In words: a flag is easy to read past, and a prefix is not the answer.
        let warning = if a.truncated {
            " — INCOMPLETE: this is a truncated prefix of the data, not the whole answer"
        } else {
            ""
        };
        format!(
            "- **{}** {} [{}] ({}, {what}, {} bytes) from step '{}'{via} — download: {} — expires: {}{warning}",
            a.id,
            a.name,
            word(a.origin),
            word(a.format),
            a.bytes,
            a.step_id,
            download_path(&ctx, a),
            iso(a.expires_at),
        )
    };
    Ok(listed.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Get {
    run_id: String,
    artifact_id: String,
}

async fn get(ctx: Ctx, args: Get) -> Outcome {
    let a = artifact(&ctx, &args.run_id, &args.artifact_id).await?;
    let mut lines = vec![
        format!("Artifact: {}", a.id),
        format!("Run: {}", a.run_id),
        format!("Step: {}", a.step_id),
        format!("Name: {}", a.name),
        format!("Origin: {}", word(a.origin)),
        format!("Format: {} (filename {})", word(a.format), a.filename()),
        format!("Shape: {}", word(a.shape)),
        format!("Items: {}", a.items),
        format!("Stored bytes: {}", a.bytes),
        format!("Truncated: {}", spelled(a.truncated)),
        format!("Created: {}", iso(a.created_at)),
        format!("Expires: {}", iso(a.expires_at)),
        format!("Download: {}", download_path(&ctx, &a)),
    ];
    let source = source(&a);
    if !source.is_empty() {
        lines.push(format!("Source: {source}"));
    }
    if matches!(a.origin, ArtifactOrigin::Datasource) {
        lines.push(
            "Note: this is a raw data source result, not a curated export. It is not pinned, so it is swept on the \
             ordinary stream TTL at the expiry above and the download then returns 410."
                .into(),
        );
    }
    if a.truncated {
        lines.push(
            "WARNING: this artifact is a truncated prefix of the data, not the whole answer. Do not present a \
             download of it as complete."
                .into(),
        );
    }
    lines.push(
        "Read the bytes with read_run_data_artifact; the Download URL above needs a user token and will reject an \
         API key."
            .into(),
    );
    Ok(lines.join("\n"))
}

#[derive(Deserialize)]
struct Read {
    run_id: String,
    artifact_id: String,
    offset: i64,
    limit: i64,
}

/// A page of the file by bytes. It may split a line or a character; readers
/// put the pages together before they parse them.
async fn read(ctx: Ctx, args: Read) -> Outcome {
    let a = artifact(&ctx, &args.run_id, &args.artifact_id).await?;
    let id = &a.id;
    let gone = |error: Error| match error {
        Error::NotFound(why) => Stop::Say(format!("The bytes of artifact '{id}' are gone (swept or deleted): {why}")),
        Error::Conflict(why) => Stop::Say(format!("Artifact '{id}' cannot be read: {why}")),
        other => other.into(),
    };
    let mut file = ctx.app.artifacts.open(&a).await.map_err(gone)?;
    let offset = usize::try_from(args.offset).unwrap_or(0);
    let limit = usize::try_from(args.limit).unwrap_or(1).clamp(1, READ_LIMIT);
    let (mut page, mut seen) = (Vec::new(), 0_usize);
    // One byte more than the page tells whether something follows.
    while page.len() <= limit {
        let Some(chunk) = file.body.try_next().await.map_err(gone)? else { break };
        let rest = chunk.get(offset.saturating_sub(seen)..).unwrap_or_default();
        page.extend_from_slice(&rest[..rest.len().min(limit + 1 - page.len())]);
        seen += chunk.len();
    }
    let more = page.len() > limit;
    page.truncate(limit);
    let end = offset + page.len();
    let mut lines = vec![
        format!("Artifact: {id} ({}, {} items, {} stored bytes)", word(a.format), a.items, a.bytes),
        format!("Bytes {offset}-{end} of this read."),
    ];
    if a.truncated {
        lines.push(
            "WARNING: the artifact itself is a truncated prefix of the data. Do not present it as complete.".into(),
        );
    }
    if more {
        lines.push(format!("More content follows. Read on with offset={end}."));
    }
    Ok(format!("{}\n---\n{}", lines.join("\n"), String::from_utf8_lossy(&page)))
}
