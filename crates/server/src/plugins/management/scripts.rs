//! The library of Python scripts steps refer to.

use carrier_core::json;
use carrier_core::model::Permission;
use carrier_steps::scripts::ScriptDefinition;
use serde::Deserialize;

use super::resolve::{self, or};
use super::tool::{say, Ctx, Nothing, Outcome, Tool};
use crate::http::segment;
use crate::routes::managed;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_scripts", Permission::Read, list),
        Tool::new("get_script", Permission::Read, get),
        Tool::new("create_script", Permission::Write, create),
        Tool::new("update_script", Permission::Write, update),
        Tool::new("delete_script", Permission::Delete, delete),
    ]
}

fn chars(code: &str) -> usize {
    code.chars().count()
}

fn size(code: &str) -> String {
    format!("{} chars, {} lines", chars(code), code.lines().count())
}

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let mut scripts = ctx.app.scripts.list(&ctx.caller).await?;
    if scripts.is_empty() {
        return say("No scripts found.");
    }
    scripts.sort_by(|a, b| a.id.cmp(&b.id));
    let line = |s: &ScriptDefinition| {
        let about = or(s.description.as_deref().unwrap_or_default(), "(no description)");
        format!("- **{}** ({}): {about} — {}", s.id, or(&s.name, &s.id), size(&s.code))
    };
    Ok(scripts.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Get {
    script_id: String,
    include_code: bool,
}

async fn get(ctx: Ctx, args: Get) -> Outcome {
    let script = resolve::script(&ctx, &args.script_id).await?;
    let about = or(script.description.as_deref().unwrap_or_default(), "(none)");
    let name = or(&script.name, "(unnamed)");
    let head = format!("Script: {}\nName: {name}\nDescription: {about}\nSize: {}", script.id, size(&script.code));
    Ok(if args.include_code { format!("{head}\n--- code ---\n{}", script.code) } else { head })
}

#[derive(Deserialize)]
struct Create {
    script_id: String,
    name: String,
    code: String,
    description: String,
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    let id = &args.script_id;
    if let Some(existing) = ctx.app.scripts.find(&ctx.caller, id).await? {
        let size = chars(&existing.code);
        return say(format!("Script '{id}' already exists ({size} chars). Use update_script to change it."));
    }
    let description = Some(&args.description).filter(|text| !text.is_empty());
    let body = json!({ "id": id, "name": args.name, "code": args.code, "description": description });
    ctx.post("/scripts", &body).await?;
    Ok(format!("Script '{id}' created ({}).", size(&args.code)))
}

#[derive(Deserialize)]
struct Update {
    script_id: String,
    name: Option<String>,
    code: Option<String>,
    description: Option<String>,
}

async fn update(ctx: Ctx, args: Update) -> Outcome {
    let script = resolve::script(&ctx, &args.script_id).await?;
    // A script that shrank or became empty is worth noticing.
    let size = args.code.as_ref().map(|code| format!(" ({} -> {} chars)", chars(&script.code), chars(code)));
    let body = json!({
        "name": args.name.unwrap_or(script.name),
        "code": args.code.unwrap_or(script.code),
        "description": args.description.or(script.description),
    });
    ctx.put(&format!("/scripts/{}", segment(&script.id)), &body).await?;
    Ok(format!("Script '{}' updated{}.", script.id, size.unwrap_or_default()))
}

#[derive(Deserialize)]
struct Delete {
    script_id: String,
}

/// Not while a workflow the caller sees uses it: the step would fail.
async fn delete(ctx: Ctx, args: Delete) -> Outcome {
    let script = resolve::script(&ctx, &args.script_id).await?;
    let mut users = Vec::new();
    for workflow in ctx.app.workflows.list(&ctx.caller).await? {
        let uses =
            |step: &&carrier_core::step::Step| step.config.get("script_id").is_some_and(|id| *id == script.id.as_str());
        users.extend(workflow.steps.iter().filter(uses).map(|step| format!("{}:{}", workflow.id, step.id)));
    }
    if !users.is_empty() {
        return say(format!(
            "Script '{}' is still referenced by {}. Point those steps elsewhere first, or delete the workflow.",
            script.id,
            users.join(", ")
        ));
    }
    managed::delete(&ctx.app.managed, &ctx.app.scripts, &ctx.caller, &script.id).await?;
    Ok(format!("Script '{}' deleted.", script.id))
}
