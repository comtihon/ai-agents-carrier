//! Concurrency limits of workflows, agents and runtimes.

use axum::http::StatusCode;
use carrier_core::model::Permission;
use carrier_core::{json, Value};
use serde::Deserialize;

use super::resolve;
use super::tool::{say, worded, Ctx, Outcome, Tool};
use crate::http::{segment, Refused};
use crate::plugins::python_json::pretty;

const LIMITS: &str = "/concurrency/limits";

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_concurrency_limits", Permission::Read, list),
        Tool::new("set_concurrency_limit", Permission::Write, set),
        Tool::new("delete_concurrency_limit", Permission::Write, delete),
    ]
}

#[derive(Deserialize)]
struct Kind {
    kind: String,
}

async fn list(ctx: Ctx, args: Kind) -> Outcome {
    let limits = ctx.get(&format!("{LIMITS}?kind={}", segment(&args.kind))).await?;
    let empty = |limits: &Value| limits.as_object().is_some_and(|kinds| kinds.values().all(|kind| *kind == json!([])));
    if empty(&limits) {
        return say("No concurrency limits that you can see.");
    }
    Ok(pretty(&limits))
}

/// The item of a limit, as the tools name it.
struct Item {
    /// What the route takes, without the limit.
    body: Value,
    key: String,
}

/// Workflows and agents go by id or name, as in the other tools.
async fn item(ctx: &Ctx, kind: &str, id: &str, agent: &str) -> Outcome<Item> {
    let (id, agent) = (id.trim(), agent.trim());
    match kind {
        "workflow" => {
            let id = resolve::workflow(ctx, id).await?.id;
            Ok(Item { key: format!("workflow:{id}"), body: json!({"kind": kind, "workflow_id": id}) })
        }
        "agent" => {
            let id = resolve::agent(ctx, id).await?.id;
            Ok(Item { key: format!("agent:{id}"), body: json!({"kind": kind, "agent_id": id}) })
        }
        "runtime" if agent.is_empty() => say("A runtime limit needs agent: the agent's name on the machine."),
        "runtime" => {
            let body = json!({"kind": kind, "runner_id": id, "acp_agent": agent});
            Ok(Item { body, key: format!("runner:{id}:{agent}") })
        }
        _ => say("kind must be workflow, agent or runtime."),
    }
}

fn path(key: &str) -> String {
    format!("{LIMITS}/{}", segment(key))
}

#[derive(Deserialize)]
struct Limit {
    kind: String,
    id: String,
    limit: i64,
    agent: String,
}

async fn set(ctx: Ctx, args: Limit) -> Outcome {
    let Item { mut body, key } = item(&ctx, &args.kind, &args.id, &args.agent).await?;
    let Some(limit) = u32::try_from(args.limit).ok().filter(|limit| *limit > 0) else {
        return say("limit must be at least 1; delete_concurrency_limit removes one.");
    };
    body["limit"] = json!(limit);
    let saved = match ctx.post(LIMITS, &body).await {
        Err(refused) if refused.status == StatusCode::CONFLICT => {
            ctx.put(&path(&key), &json!({ "limit": limit })).await
        }
        created => created,
    };
    worded::<_, Refused>(saved, |why| why)?;
    Ok(format!("At most {limit} at once for {key}; more queue."))
}

#[derive(Deserialize)]
struct Which {
    kind: String,
    id: String,
    agent: String,
}

async fn delete(ctx: Ctx, args: Which) -> Outcome {
    let Item { key, .. } = item(&ctx, &args.kind, &args.id, &args.agent).await?;
    worded::<_, Refused>(ctx.delete(&path(&key)).await, |why| why)?;
    Ok(format!("{key} has no concurrency limit any more."))
}
