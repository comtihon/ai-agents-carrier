//! Runtime pools: machines of several people that share the work.

use carrier_core::model::Permission;
use carrier_core::{json, Value};
use serde::Deserialize;

use super::tool::{say, Ctx, Nothing, Outcome, Stop, Tool};
use super::resolve;
use crate::http::{segment, Refused};
use crate::plugins::python_json::pretty;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_runtime_pools", Permission::Read, list),
        Tool::new("get_runtime_pool", Permission::Read, get),
        Tool::new("create_runtime_pool", Permission::Write, create),
        Tool::new("update_runtime_pool", Permission::Write, update),
        Tool::new("delete_runtime_pool", Permission::Delete, delete),
        Tool::new("join_runtime_pool", Permission::Write, join),
        Tool::new("leave_runtime_pool", Permission::Write, leave),
    ]
}

fn reachable(result: Result<Value, Refused>) -> Outcome<Value> {
    result.map_err(|refused| {
        if refused.is_no_route() {
            Stop::Say("Runtime pools are not available on this deployment.".into())
        } else {
            refused.into()
        }
    })
}

fn path(id: &str) -> String {
    format!("/runtime-pools/{}", segment(id))
}

/// The pool, as the caller sees it.
async fn pool(ctx: &Ctx, id: &str) -> Outcome<Value> {
    let missing = |refused: &Refused| refused.status.as_u16() == 404 && !refused.is_no_route();
    match ctx.get(&path(id)).await {
        Err(refused) if missing(&refused) => say(format!("Runtime pool '{id}' not found.")),
        found => reachable(found),
    }
}

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let pools = reachable(ctx.get("/runtime-pools").await)?;
    Ok(if pools == json!([]) { "No runtime pools.".into() } else { pretty(&pools) })
}

#[derive(Deserialize)]
struct Which {
    pool_id: String,
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    Ok(pretty(&pool(&ctx, &args.pool_id).await?))
}

fn check_visibility(visibility: Option<&str>) -> Outcome<()> {
    match visibility {
        None | Some("private" | "team" | "public") => Ok(()),
        Some(_) => say("visibility must be private, team or public."),
    }
}

#[derive(Deserialize)]
struct Create {
    pool_id: String,
    name: String,
    description: String,
    visibility: Option<String>,
    team_id: Option<String>,
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    check_visibility(args.visibility.as_deref())?;
    let id = &args.pool_id;
    let body = json!({
        "id": id,
        "name": args.name,
        "description": Some(args.description).filter(|text| !text.is_empty()),
        "visibility": args.visibility,
        "team_id": args.team_id,
    });
    match ctx.post("/runtime-pools", &body).await {
        Err(refused) if refused.status.as_u16() == 409 => return say(format!("Runtime pool '{id}' already exists.")),
        created => reachable(created)?,
    };
    Ok(format!("Runtime pool '{id}' created. Owners of runner agents add them with join_runtime_pool."))
}

#[derive(Deserialize)]
struct Update {
    pool_id: String,
    name: Option<String>,
    description: Option<String>,
    visibility: Option<String>,
    team_id: Option<String>,
}

async fn update(ctx: Ctx, args: Update) -> Outcome {
    check_visibility(args.visibility.as_deref())?;
    pool(&ctx, &args.pool_id).await?;
    let body = json!({
        "name": args.name,
        "description": args.description,
        "visibility": args.visibility,
        "team_id": args.team_id,
    });
    ctx.put(&path(&args.pool_id), &body).await?;
    Ok(format!("Runtime pool '{}' updated.", args.pool_id))
}

async fn delete(ctx: Ctx, args: Which) -> Outcome {
    pool(&ctx, &args.pool_id).await?;
    ctx.delete(&path(&args.pool_id)).await?;
    Ok(format!("Runtime pool '{}' deleted.", args.pool_id))
}

#[derive(Deserialize)]
struct Member {
    pool_id: String,
    agent_id: String,
}

async fn join(ctx: Ctx, args: Member) -> Outcome {
    let id = &args.pool_id;
    pool(&ctx, id).await?;
    let agent = resolve::agent(&ctx, &args.agent_id).await?;
    ctx.post(&format!("{}/members", path(id)), &json!({ "agent_id": agent.id })).await?;
    Ok(format!(
        "Agent '{}' joined runtime pool '{id}': workflows using the pool may now run on its machine. Leave with \
         leave_runtime_pool.",
        agent.id
    ))
}

async fn leave(ctx: Ctx, args: Member) -> Outcome {
    let (id, agent) = (&args.pool_id, &args.agent_id);
    pool(&ctx, id).await?;
    ctx.delete(&format!("{}/members/{}", path(id), segment(agent))).await?;
    Ok(format!("Agent '{agent}' left runtime pool '{id}'."))
}
