//! Definition repositories. No tool takes or returns a credential or a
//! webhook secret: both would end up in the transcript of a model. They are
//! set in the user interface.

use carrier_core::model::Permission;
use carrier_core::{json, Value};
use carrier_expr::python_str;
use serde::Deserialize;

use super::resolve::text;
use super::tool::{say, worded, Ctx, Nothing, Outcome, Tool};
use crate::http::{segment, Refused};
use crate::plugins::python_json::pretty;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_definition_repos", Permission::Read, list),
        Tool::new("get_definition_repo", Permission::Read, get),
        Tool::new("create_definition_repo", Permission::Write, create),
        Tool::new("update_definition_repo", Permission::Write, update),
        Tool::new("delete_definition_repo", Permission::Delete, delete),
        Tool::new("sync_definition_repo", Permission::Write, sync),
    ]
}

/// The answer of a route; every reason for a refusal is worth telling.
fn told(result: Result<Value, Refused>) -> Outcome<Value> {
    match result {
        Err(refused) if refused.is_no_route() => say("Definition repositories are not enabled on this carrier."),
        // `Unavailable`: switched off.
        Err(refused) if refused.status.as_u16() == 503 => say(refused.text()),
        result => worded(result, |why| format!("Refused: {why}")),
    }
}

fn path(id: &str) -> String {
    format!("/definition-repos/{}", segment(id))
}

async fn synced(ctx: &Ctx, id: &str) -> Outcome<Value> {
    Ok(told(ctx.post(&format!("{}/sync", path(id)), &json!({})).await)?["status"].take())
}

const LISTED: [&str; 10] =
    ["id", "name", "url", "ref", "path", "mode", "visibility", "team_id", "trusted", "enabled"];

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let found = told(ctx.get("/definition-repos").await)?;
    let short = |repo: &Value| {
        let fields = LISTED.iter().chain(&["status"]);
        Value::Object(fields.map(|name| ((*name).to_owned(), repo[*name].clone())).collect())
    };
    let repos: Vec<Value> = found["repos"].as_array().into_iter().flatten().map(short).collect();
    if repos.is_empty() {
        return say("No definition repositories. Add one with create_definition_repo.");
    }
    Ok(pretty(&json!(repos)))
}

#[derive(Deserialize)]
struct Which {
    repo_id: String,
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    Ok(pretty(&told(ctx.get(&path(&args.repo_id)).await)?))
}

#[derive(Deserialize)]
struct Create {
    repo_id: String,
    url: String,
    name: String,
    #[serde(rename = "ref")]
    git_ref: String,
    path: String,
    mode: String,
    visibility: String,
    team_id: String,
    trusted: bool,
    prune: bool,
    enabled: bool,
    poll_interval_s: i64,
}

fn count(status: &Value, field: &str) -> usize {
    status[field].as_array().map_or(0, Vec::len)
}

/// ` — <error>`, when the last sync failed.
fn failure(status: &Value) -> String {
    match text(status, "error") {
        "" => String::new(),
        error => format!(" — {error}"),
    }
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    let body = json!({
        "id": args.repo_id,
        "url": args.url,
        "name": args.name,
        "ref": args.git_ref,
        "path": args.path,
        "mode": args.mode,
        "visibility": args.visibility,
        "team_id": Some(args.team_id).filter(|id| !id.is_empty()),
        "trusted": args.trusted,
        "prune": args.prune,
        "enabled": args.enabled,
        "poll_interval_s": args.poll_interval_s,
    });
    let made = told(ctx.post("/definition-repos", &body).await)?;
    let status = if args.enabled { synced(&ctx, &args.repo_id).await? } else { made["status"].clone() };
    let commit = match text(&status, "commit") {
        "" => String::new(),
        commit => format!(" at {}", commit.chars().take(12).collect::<String>()),
    };
    let hook = if made["webhook_secret"].is_string() {
        "A webhook secret was generated; open the repository in Administration → Repositories and rotate it there to \
         see it."
    } else {
        "Webhooks are unavailable (no KMS key or WEBHOOK_SECRET)."
    };
    Ok(format!(
        "Definition repository '{}' added ({}, {}, {}). Sync: {}{commit}{}, counts {}, {} problem(s). {hook} Private \
         repositories need credentials, which are set in the UI only.",
        args.repo_id,
        args.mode,
        args.visibility,
        if args.trusted { "trusted" } else { "untrusted" },
        text(&status, "state"),
        failure(&status),
        python_str(&status["counts"]),
        count(&status, "problems"),
    ))
}

#[derive(Deserialize)]
struct Update {
    repo_id: String,
    name: Option<String>,
    url: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    path: Option<String>,
    mode: Option<String>,
    visibility: Option<String>,
    team_id: Option<String>,
    trusted: Option<bool>,
    prune: Option<bool>,
    enabled: Option<bool>,
    poll_interval_s: Option<i64>,
}

async fn update(ctx: Ctx, args: Update) -> Outcome {
    let id = &args.repo_id;
    let current = told(ctx.get(&path(id)).await)?;
    let given = [
        ("name", json!(args.name)),
        ("url", json!(args.url)),
        ("ref", json!(args.git_ref)),
        ("path", json!(args.path)),
        ("mode", json!(args.mode)),
        ("visibility", json!(args.visibility)),
        ("team_id", json!(args.team_id)),
        ("trusted", json!(args.trusted)),
        ("prune", json!(args.prune)),
        ("enabled", json!(args.enabled)),
        ("poll_interval_s", json!(args.poll_interval_s)),
        ("owner_id", Value::Null),
    ];
    let mut body = json!({});
    for (name, value) in given {
        body[name] = if value.is_null() { current[name].clone() } else { value };
    }
    // Without a secret in it, the stored one is kept.
    for name in ["kind", "username", "known_hosts"] {
        body["auth"][name] = current["auth"][name].clone();
    }
    let saved = told(ctx.put(&path(id), &body).await)?;
    let status = if saved["enabled"] == true { synced(&ctx, id).await? } else { saved["status"].clone() };
    Ok(format!("Definition repository '{id}' updated. Sync: {}{}", text(&status, "state"), failure(&status)))
}

#[derive(Deserialize)]
struct Delete {
    repo_id: String,
    keep_items: bool,
}

async fn delete(ctx: Ctx, args: Delete) -> Outcome {
    let (id, keep) = (&args.repo_id, args.keep_items);
    let gone = told(ctx.delete(&format!("{}?keep_items={keep}", path(id))).await)?;
    let how = if keep { "detached (kept as ordinary items)" } else { "deleted, runners revoked" };
    Ok(format!("Definition repository '{id}' removed; {} item(s) {how}.", count(&gone, "items")))
}

async fn sync(ctx: Ctx, args: Which) -> Outcome {
    Ok(pretty(&synced(&ctx, &args.repo_id).await?))
}
