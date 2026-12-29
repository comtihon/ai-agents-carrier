//! Creating and changing workflow definitions.

use std::collections::BTreeSet;

use carrier_core::model::Permission;
use carrier_core::step::Step;
use carrier_core::{json, Object, Value};
use carrier_workflow::definition::{apply_layout, implicit_edges, Edge};
use serde::Deserialize;

use super::tool::{parsed, say, Ctx, Outcome, Stop, Tool};
use super::workflow_draft::{self, drafts_only, editable};
use crate::http::segment;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("create_workflow", Permission::Write, create),
        Tool::new("update_workflow", Permission::Write, update),
    ]
}

const BRAIN_ACCESS: [&str; 3] = ["none", "read", "write"];

/// Refuse a level of access to the shared memory that does not exist.
pub fn check_brain_access(value: Option<&str>) -> Outcome<()> {
    match value.filter(|value| !BRAIN_ACCESS.contains(value)) {
        Some(value) => say(format!("Invalid brain_access '{value}'. Must be one of: {}.", BRAIN_ACCESS.join(", "))),
        None => Ok(()),
    }
}

/// A list, or the same separated by commas.
fn prefixes(given: Value) -> Outcome<Option<Value>> {
    match given {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.split(',').collect())),
        Value::Array(entries) if entries.iter().all(Value::is_string) => Ok(Some(entries.into())),
        _ => say("brain_write_prefixes must be a list of strings or a comma-separated string."),
    }
}

/// Steps as sent, and what carrier will make of them.
struct Steps {
    sent: Vec<Step>,
    implied: BTreeSet<Edge>,
}

impl Steps {
    fn parse(name: &str, text: &str) -> Outcome<Self> {
        let steps = parsed(name, text)?;
        if !steps.is_array() {
            return say(format!("{name} must be a JSON array."));
        }
        let sent: Vec<Step> = serde_path_to_error::deserialize(steps)
            .map_err(|error| Stop::Say(format!("Invalid {name}: {}: {}", error.path(), error.inner())))?;
        Ok(Self { implied: implicit_edges(&sent), sent })
    }

    /// Say which edges came from the order of the steps rather than from a
    /// `next`, and which code moved to the library: nobody notices otherwise.
    fn notes(&self, saved: &Value) -> String {
        let mut notes = String::new();
        let stored = saved["steps"].as_array().into_iter().flatten();
        let captured = stored.zip(&self.sent).filter(|(_, sent)| !sent.config.contains_key("script_id"));
        let captured: Vec<String> =
            captured.filter_map(|(step, _)| Some(format!("'{}'", step["script_id"].as_str()?))).collect();
        if !captured.is_empty() {
            notes.push_str(" Inline python bodies were saved to the script library as ");
            notes.push_str(&captured.join(", "));
            notes.push_str(" and the steps now reference them by script_id.");
        }
        if !self.implied.is_empty() {
            let edges: Vec<String> = self.implied.iter().map(|(from, to)| format!("{from} → {to}")).collect();
            notes.push_str(" Note: step order implied ");
            notes.push_str(&edges.join(", "));
            notes.push_str(
                ". These are now explicit `next` values; set `next: END` on a step that should terminate instead.",
            );
        }
        notes
    }
}

fn on_finish(text: &str) -> Outcome<Option<Value>> {
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(json!(Steps::parse("on_finish_json", text)?.sent)))
}

#[derive(Deserialize)]
struct Create {
    workflow_id: String,
    name: String,
    description: String,
    steps_json: String,
    use_storage: bool,
    enabled: bool,
    use_meta_llm: bool,
    brain_access: String,
    brain_write_prefixes: Value,
    fail_on_quota: bool,
    on_finish_json: String,
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    check_brain_access(Some(&args.brain_access))?;
    let prefixes = prefixes(args.brain_write_prefixes)?;
    let steps = Steps::parse("steps_json", &args.steps_json)?;
    let on_finish = on_finish(&args.on_finish_json)?;
    let id = &args.workflow_id;
    if ctx.app.workflows.find(&ctx.caller, id).await?.is_some() {
        return say(format!("Workflow '{id}' already exists. Use update_workflow to modify it."));
    }
    if drafts_only(&ctx) && ctx.app.drafts.find(&ctx.caller, id).await?.is_some() {
        return say(format!("There is a draft of workflow '{id}' already. Use update_workflow to modify it."));
    }
    // Nobody drew this workflow, so its canvas is laid out here.
    let mut ui = Object::new();
    apply_layout(&mut ui, &steps.sent, false);
    let body = json!({
        "id": id,
        "name": args.name,
        "description": args.description,
        "steps": steps.sent,
        "on_finish": on_finish,
        "ui": ui,
        "use_storage": args.use_storage,
        "enabled": args.enabled,
        "use_meta_llm": args.use_meta_llm,
        "fail_on_quota": args.fail_on_quota,
        "brain_access": args.brain_access,
        "brain_write_prefixes": prefixes,
    });
    if drafts_only(&ctx) {
        let problems = workflow_draft::save(&ctx, id, &body).await?;
        let count = steps.sent.len();
        let notes = steps.notes(&Value::Null);
        return Ok(format!(
            "Workflow '{id}' was drafted with {count} step(s). It does not exist until the user publishes the draft.\
             {notes}{problems}"
        ));
    }
    let saved = ctx.post("/workflows", &body).await?;
    let disabled = if args.enabled { "" } else { " It is disabled and will not start until enabled." };
    let storage = if args.use_storage { " Storage is enabled." } else { "" };
    let count = steps.sent.len();
    Ok(format!("Workflow '{id}' created with {count} step(s).{disabled}{storage}{}", steps.notes(&saved)))
}

#[derive(Deserialize)]
struct Update {
    workflow_id: String,
    name: Option<String>,
    description: Option<String>,
    steps_json: String,
    enabled: Option<bool>,
    use_storage: Option<bool>,
    use_meta_llm: Option<bool>,
    relayout: bool,
    brain_access: Option<String>,
    brain_write_prefixes: Value,
    fail_on_quota: Option<bool>,
    on_finish_json: String,
}

async fn update(ctx: Ctx, args: Update) -> Outcome {
    check_brain_access(args.brain_access.as_deref())?;
    let prefixes = prefixes(args.brain_write_prefixes)?;
    let stored = editable(&ctx, &args.workflow_id).await?.workflow;
    let id = &stored.id;
    if stored.readonly {
        return say(format!("Workflow '{id}' is read-only and cannot be modified."));
    }
    let steps = match args.steps_json.as_str() {
        "" => None,
        text => Some(Steps::parse("steps_json", text)?),
    };
    let on_finish = on_finish(&args.on_finish_json)?;
    let sent = steps.as_ref().map_or(&stored.steps, |steps| &steps.sent);
    let mut ui = stored.ui.clone();
    // Whoever arranged the canvas keeps their arrangement; new steps are placed.
    if steps.is_some() || args.relayout {
        apply_layout(&mut ui, sent, args.relayout);
    }
    let body = json!({
        "name": args.name.unwrap_or(stored.name),
        "description": args.description.unwrap_or(stored.description),
        "steps": sent,
        "on_finish": on_finish,
        "ui": ui,
        "use_storage": args.use_storage,
        "enabled": args.enabled,
        "use_meta_llm": args.use_meta_llm,
        "fail_on_quota": args.fail_on_quota,
        "brain_access": args.brain_access,
        "brain_write_prefixes": prefixes,
    });
    if drafts_only(&ctx) {
        let problems = workflow_draft::save(&ctx, id, &body).await?;
        let notes = steps.map(|steps| steps.notes(&Value::Null)).unwrap_or_default();
        return Ok(format!(
            "The draft of workflow '{id}' was updated. The live workflow stays as it is until the user publishes the \
             draft.{notes}{problems}"
        ));
    }
    let saved = ctx.put(&format!("/workflows/{}", segment(id)), &body).await?;
    let disabled = if saved["enabled"] == false { " It is disabled and will not start." } else { "" };
    let notes = steps.map(|steps| steps.notes(&saved)).unwrap_or_default();
    Ok(format!("Workflow '{id}' updated.{disabled}{notes}"))
}
