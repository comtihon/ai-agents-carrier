//! Runs: start, list, read.

use carrier_core::json;
use carrier_core::model::{Permission, ResourceKind};
use carrier_core::ports::{RunFilter, StartRun};
use carrier_core::Value;
use carrier_expr::{python_str, truthy};
use serde::Deserialize;

use super::resolve::{self, or};
use super::tool::{say, worded, Ctx, Outcome, Tool};
use crate::plugins::python_json::{dumps, dumps_unicode};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("run_workflow", Permission::Write, start),
        Tool::new("list_runs", Permission::Read, list),
        Tool::new("get_run", Permission::Read, get),
    ]
}

/// The `__event__` of the answer to a started run; the chat stream passes it
/// on to the client.
pub const STARTED: &str = "workflow_started";

#[derive(Deserialize)]
struct Start {
    workflow_id: String,
    request: String,
}

async fn start(ctx: Ctx, args: Start) -> Outcome {
    let workflow = resolve::workflow(&ctx, &args.workflow_id).await?;
    let request = StartRun { workflow_id: workflow.id.clone(), user_request: args.request, ..StartRun::default() };
    let run = worded(ctx.app.runs.start_as(&ctx.caller, request).await, |why| why)?;
    Ok(dumps(&json!({
        "__event__": STARTED,
        "run_id": run.id,
        "workflow_id": workflow.id,
        "workflow_name": or(&workflow.name, &workflow.id),
    })))
}

#[derive(Deserialize)]
struct List {
    workflow_id: Option<String>,
    limit: i64,
}

async fn list(ctx: Ctx, args: List) -> Outcome {
    let hidden = ctx.app.catalog.hidden_ids(&ctx.caller, ResourceKind::Workflow).await?;
    let wanted = args.workflow_id.filter(|id| !id.is_empty());
    let mut runs = Vec::new();
    if !wanted.as_ref().is_some_and(|id| hidden.contains(id)) {
        let filter = RunFilter {
            workflow_ids: wanted.map(|id| vec![id]),
            exclude_workflow_ids: hidden,
            limit: u32::try_from(args.limit.clamp(1, 20)).unwrap_or(20),
            ..RunFilter::default()
        };
        runs = ctx.app.run_store.list(&filter).await?.0;
    }
    if runs.is_empty() {
        return say("No runs found.");
    }
    let line = |run: &carrier_core::model::Run| {
        let started = run.created_at.format("%Y-%m-%d %H:%M:%S%.6f%:z");
        format!("- **{}** ({}) — status: {}, started: {started}", run.id, run.graph_id, status(&json!(run.status)))
    };
    Ok(runs.iter().map(line).collect::<Vec<_>>().join("\n"))
}

fn status(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// Values of the state that are shown, and how much of each.
const KEYS: usize = 12;
const VALUE_CHARS: usize = 600;

/// The first `chars` of `text`, saying how long it is.
pub fn cut(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((end, _)) => format!("{}… [{} chars total]", &text[..end], text.chars().count()),
        None => text.to_owned(),
    }
}

/// `value` as JSON on one line, cut.
pub fn compact(value: &Value) -> String {
    cut(&dumps_unicode(value), VALUE_CHARS)
}

#[derive(Deserialize)]
struct Get {
    run_id: String,
}

async fn get(ctx: Ctx, args: Get) -> Outcome {
    let run =
        worded(ctx.app.runs.get(&ctx.caller, &args.run_id).await, |_| format!("Run '{}' not found.", args.run_id))?;
    let (state_of_run, outcome) = (json!(run.status), json!(run.outcome()));
    let mut parts = vec![
        format!("Run: {}", run.id),
        format!("Workflow: {}", run.graph_id),
        format!("Status: {}", status(&state_of_run)),
    ];
    if outcome.is_string() && outcome != state_of_run {
        parts.push(format!("Outcome: {}", status(&outcome)));
    }
    if let Some(pause) = &run.pause {
        let pause = json!(pause);
        let field = |name: &str| python_str(&pause[name]);
        parts.push(format!("Paused until {} ({}, step {})", field("resume_at"), field("reason"), field("step_id")));
    }
    if !run.step_statuses.is_empty() {
        parts.push("Steps:".into());
        parts.extend(run.step_statuses.iter().map(|(id, state)| format!("  - {id}: {}", status(&json!(state)))));
    }
    let shown: Vec<(&String, &Value)> = run.state.iter().filter(|(key, _)| !key.starts_with('_')).collect();
    if !shown.is_empty() {
        let names: Vec<&str> = shown.iter().map(|(key, _)| key.as_str()).collect();
        parts.push(format!("State keys: {}", names.join(", ")));
        parts.extend(shown.iter().take(KEYS).map(|(key, value)| format!("  {key}: {}", compact(value))));
        if shown.len() > KEYS {
            parts.push(format!("  … {} more key(s) not shown", shown.len() - KEYS));
        }
    }
    for (label, key) in [("Failed step", "__failed_step__"), ("Error", "error")] {
        if let Some(value) = run.state.get(key).filter(|value| truthy(value)) {
            parts.push(format!("{label}: {}", python_str(value).chars().take(500).collect::<String>()));
        }
    }
    Ok(parts.join("\n"))
}
