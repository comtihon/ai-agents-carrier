//! Connected machines: how much they run at once, and which release of the
//! proxy they run.

use axum::http::Method;
use carrier_core::model::Permission;
use carrier_core::{json, Value};
use serde::Deserialize;

use super::resolve::{or, text};
use super::tool::{say, worded, Ctx, Nothing, Outcome, Tool};
use crate::http::{segment, Refused};
use crate::plugins::python_json::{dumps, pretty};

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_agent_concurrency", Permission::Read, list_concurrency),
        Tool::new("update_runner_concurrency", Permission::Write, limit),
        Tool::new("list_runner_versions", Permission::Read, versions),
        Tool::new("set_runner_proxy_version", Permission::Write, set_version),
        Tool::new("set_runner_auto_update", Permission::Write, set_auto_update),
        Tool::new("retry_runner_update", Permission::Write, retry),
    ]
}

#[derive(Deserialize)]
struct Concurrency {
    key: Option<String>,
}

async fn list_concurrency(ctx: Ctx, args: Concurrency) -> Outcome {
    let key = args.key.filter(|key| !key.is_empty()).map(|key| format!("?key={}", segment(&key)));
    let entries = match ctx.get(&format!("/agent-runtimes/concurrency{}", key.unwrap_or_default())).await {
        Err(refused) if refused.is_no_route() => json!([]),
        listed => listed?,
    };
    if entries == json!([]) {
        return say("No agent runtime has a concurrency limit, holders or waiters.");
    }
    Ok(pretty(&entries))
}

fn path(id: &str) -> String {
    format!("/acp/runners/{}", segment(id))
}

/// The machine, as the caller sees it.
async fn runner(ctx: &Ctx, id: &str) -> Outcome<Value> {
    match ctx.get(&path(id)).await {
        Err(refused) if refused.is_no_route() => say("Runners are not available."),
        Err(refused) if refused.status.as_u16() == 404 => say(format!("Runner '{id}' not found.")),
        found => Ok(found?),
    }
}

fn title(runner: &Value) -> String {
    or(text(runner, "name"), text(runner, "id")).to_owned()
}

#[derive(Deserialize)]
struct Limit {
    runner_id: String,
    agent: String,
    max_concurrency: i64,
}

async fn limit(ctx: Ctx, args: Limit) -> Outcome {
    let name = title(&runner(&ctx, &args.runner_id).await?);
    let Ok(most) = u32::try_from(args.max_concurrency) else {
        return say("max_concurrency must be a positive integer (0 = no cap).");
    };
    let agent = args.agent.trim();
    let body = json!({ "agent_concurrency": { agent: most } });
    let changed = ctx.route(Method::PATCH, &path(&args.runner_id), Some(&body)).await;
    worded(changed, |why| why)?;
    Ok(match most {
        0 => format!("Runner '{name}': agent '{agent}' has no concurrency cap."),
        most => format!("Runner '{name}': agent '{agent}' runs at most {most} at once."),
    })
}

async fn versions(ctx: Ctx, _: Nothing) -> Outcome {
    match ctx.get("/acp/runners/proxy-version").await {
        Err(refused) if refused.is_no_route() => say("Runners are not available."),
        shown => Ok(pretty(&shown?)),
    }
}

#[derive(Deserialize)]
struct Version {
    #[serde(rename = "ref")]
    tag: String,
    sha: String,
    runner_id: String,
    clear: bool,
}

async fn set_version(ctx: Ctx, args: Version) -> Outcome {
    if args.tag.is_empty() && !args.clear {
        return say("Give ref (a release tag like v0.5.0), or clear=true to remove the target.");
    }
    let of_one = !args.runner_id.is_empty();
    if of_one {
        runner(&ctx, &args.runner_id).await?;
    }
    let named = |text: String| Some(text).filter(|text| !text.is_empty() && !args.clear);
    let body = json!({
        "ref": named(args.tag),
        "sha": named(args.sha),
        "runner_ids": of_one.then_some([&args.runner_id]),
    });
    let reply = match ctx.put("/acp/runners/proxy-version", &body).await {
        Err(refused) if refused.is_no_route() => return say("Runners are not available."),
        reply => worded::<_, Refused>(reply, |why| why)?,
    };
    let place = if of_one {
        format!("runner '{}'", args.runner_id)
    } else {
        "the default (runners without their own target)".into()
    };
    let target = &reply["target"];
    let head = if target.is_null() {
        format!("Target of {place} cleared.")
    } else {
        format!("Target of {place}: {} ({}).", text(target, "ref"), text(target, "sha"))
    };
    let asked = &reply["asked"];
    let asked = if carrier_expr::truthy(asked) { format!("\nAsked: {}", dumps(asked)) } else { String::new() };
    Ok(head + &asked)
}

/// Ask the machine to move to its release; what it said.
async fn ask(ctx: &Ctx, id: &str) -> Outcome {
    let reply = ctx.post(&format!("{}/update", path(id)), &json!({})).await;
    let reply = worded(reply, |why| why)?;
    Ok(carrier_expr::python_str(&reply["outcome"]))
}

#[derive(Deserialize)]
struct AutoUpdate {
    runner_id: String,
    enabled: bool,
}

async fn set_auto_update(ctx: Ctx, args: AutoUpdate) -> Outcome {
    let id = &args.runner_id;
    let name = title(&runner(&ctx, id).await?);
    let body = json!({ "proxy_auto_update": args.enabled });
    worded(ctx.route(Method::PATCH, &path(id), Some(&body)).await, |why| why)?;
    if !args.enabled {
        return Ok(format!(
            "Runner '{name}': auto-update off; it keeps its version unless given a release of its own."
        ));
    }
    Ok(format!("Runner '{name}': auto-update on; {}", ask(&ctx, id).await?))
}

#[derive(Deserialize)]
struct Which {
    runner_id: String,
}

async fn retry(ctx: Ctx, args: Which) -> Outcome {
    let name = title(&runner(&ctx, &args.runner_id).await?);
    Ok(format!("Runner '{name}': {}", ask(&ctx, &args.runner_id).await?))
}
