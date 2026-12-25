//! Setting up what integrations ship, through the same routes as the UI.

use carrier_core::json;
use carrier_core::model::Permission;
use serde::Deserialize;

use super::tool::{parsed_object, Ctx, Outcome, Tool};
use crate::http::segment;
use crate::plugins::python_json::pretty;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_integration_setups", Permission::Write, list),
        Tool::new("apply_integration_setups", Permission::Write, apply),
        Tool::new("skip_integration_setups", Permission::Write, skip),
    ]
}

/// The parts of a text with commas between them.
pub(super) fn listed(text: &str) -> Vec<&str> {
    text.split(',').map(str::trim).filter(|part| !part.is_empty()).collect()
}

fn path(integration: &str, what: &str) -> String {
    format!("/integrations/{}/setups{what}", segment(integration))
}

#[derive(Deserialize)]
struct List {
    integration: String,
    targets: String,
    options_json: String,
}

async fn list(ctx: Ctx, args: List) -> Outcome {
    let options = parsed_object("options_json", &args.options_json)?.unwrap_or_default();
    let body = json!({"targets": listed(&args.targets), "options": options});
    Ok(pretty(&ctx.post(&path(&args.integration, "/check"), &body).await?))
}

#[derive(Deserialize)]
struct Apply {
    integration: String,
    setups: String,
    targets: String,
    options_json: String,
    propose_changes: bool,
}

async fn apply(ctx: Ctx, args: Apply) -> Outcome {
    let body = json!({
        "setups": listed(&args.setups),
        "targets": listed(&args.targets),
        "options": parsed_object("options_json", &args.options_json)?.unwrap_or_default(),
        "propose_changes": args.propose_changes,
    });
    Ok(pretty(&ctx.post(&path(&args.integration, ""), &body).await?))
}

#[derive(Deserialize)]
struct Skip {
    integration: String,
    skipped: bool,
}

async fn skip(ctx: Ctx, args: Skip) -> Outcome {
    ctx.post(&path(&args.integration, "/skip"), &json!({"skipped": args.skipped})).await?;
    let what = if args.skipped { "no longer suggested" } else { "suggested again" };
    Ok(format!("The setups of '{}' are {what}.", args.integration))
}
