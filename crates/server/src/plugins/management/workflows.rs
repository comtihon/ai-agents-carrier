//! Workflow definitions: list, read, delete.

use carrier_core::json;
use carrier_core::model::Permission;
use serde::Deserialize;

use super::resolve::{self, or};
use super::tool::{say, spelled, Ctx, Nothing, Outcome, Tool};
use super::workflow_draft::{editable, Editable};
use crate::http::segment;
use crate::plugins::python_json::dumps_unicode;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_workflows", Permission::Read, list),
        Tool::new("get_workflow", Permission::Read, get),
        Tool::new("delete_workflow", Permission::Delete, delete),
    ]
}

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let workflows = ctx.app.workflows.list(&ctx.caller).await?;
    if workflows.is_empty() {
        return say("No workflows are currently configured.");
    }
    let line = |w: &carrier_core::model::WorkflowDefinition| {
        let disabled = if w.enabled { "" } else { " [DISABLED]" };
        format!("- **{}** ({}){disabled}: {}", w.id, or(&w.name, &w.id), w.description.trim())
    };
    Ok(workflows.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Get {
    workflow_id: String,
    include_steps: bool,
}

/// Steps are given whole: what is read here is what an update sends back.
async fn get(ctx: Ctx, args: Get) -> Outcome {
    let Editable { workflow: w, draft } = editable(&ctx, &args.workflow_id).await?;
    let listed: Vec<String> = w.steps.iter().map(|step| format!("{}({})", step.id, step.kind)).collect();
    let listed = if listed.is_empty() { String::new() } else { format!(" — {}", listed.join(", ")) };
    let access = json!(w.brain_access);
    let mut lines = vec![
        format!("Workflow: {}", w.id),
        format!("Name: {}", or(&w.name, "(unnamed)")),
        format!("Description: {}", or(&w.description, "(none)")),
        format!("Enabled: {}", spelled(w.enabled)),
        format!("Use storage: {}", spelled(w.use_storage)),
        format!("Use meta LLM: {}", spelled(w.use_meta_llm)),
        format!("Fail on quota: {}", spelled(w.fail_on_quota)),
        format!("Brain access: {}", access.as_str().unwrap_or_default()),
        format!("Brain write prefixes: {}", or(&w.brain_write_prefixes.join(", "), "(none)")),
        format!("Read-only: {}", spelled(w.readonly)),
        format!("Steps: {}{listed}", w.steps.len()),
    ];
    if let Some(draft) = draft {
        let what = if draft.is_new { "a new workflow that does not exist yet" } else { "changes that are not live" };
        lines.push(format!("Draft: this is the user's draft, {what}; the user publishes it"));
    }
    if args.include_steps && !w.steps.is_empty() {
        lines.push("steps_json:".into());
        lines.push(dumps_unicode(&json!(w.steps)));
    }
    if !w.on_finish.is_empty() {
        lines.push("on_finish_json:".into());
        lines.push(dumps_unicode(&json!(w.on_finish)));
    }
    Ok(lines.join("\n"))
}

#[derive(Deserialize)]
struct Delete {
    workflow_id: String,
}

async fn delete(ctx: Ctx, args: Delete) -> Outcome {
    let workflow = resolve::workflow(&ctx, &args.workflow_id).await?;
    if workflow.readonly {
        return say(format!("Workflow '{}' is read-only and cannot be deleted.", workflow.id));
    }
    ctx.delete(&format!("/workflows/{}", segment(&workflow.id))).await?;
    Ok(format!("Workflow '{}' deleted.", workflow.id))
}
