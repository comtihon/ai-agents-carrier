//! Agent definitions.

use carrier_core::model::{AgentDefinition, AgentProtocol, Owned, Permission};
use carrier_core::{json, Value};
use serde::Deserialize;

use super::resolve::{self, or};
use super::setups::listed;
use super::tool::{parsed, parsed_object, say, worded, Ctx, Nothing, Outcome, Tool};
use super::workflow_edit::check_brain_access;
use crate::http::segment;
use crate::plugins::python_json::pretty;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_agents", Permission::Read, list),
        Tool::new("get_agent", Permission::Read, get),
        Tool::new("create_agent", Permission::Write, create),
        Tool::new("update_agent", Permission::Write, update),
        Tool::new("delete_agent", Permission::Delete, delete),
    ]
}

const PROTOCOLS: [&str; 2] = ["http-poll", "acp"];
const RUNTIMES: [&str; 5] = ["local", "docker", "k8s", "runner", "pool"];

fn check_known(name: &str, value: Option<&str>, known: &[&str]) -> Outcome<()> {
    match value.filter(|value| !known.contains(value)) {
        Some(value) => say(format!("Invalid {name} '{value}'. Must be one of: {}.", known.join(", "))),
        None => Ok(()),
    }
}

/// 0 is no limit, which the API spells `null`.
fn limit(given: Option<i64>) -> Outcome<Value> {
    match given {
        None | Some(0) => Ok(Value::Null),
        Some(most) if most > 0 => Ok(most.into()),
        Some(_) => say("max_concurrency must be a positive integer (0 = no limit)."),
    }
}

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let agents = ctx.app.agents.list(&ctx.caller).await?;
    if agents.is_empty() {
        return say("No agents found.");
    }
    let line = |agent: &AgentDefinition| {
        let about = or(agent.description.as_deref().unwrap_or_default(), "(no description)");
        format!("- **{}** ({}): {about}", agent.id, agent.name)
    };
    Ok(agents.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Which {
    agent_id: String,
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    let agent = resolve::agent(&ctx, &args.agent_id).await?;
    Ok(pretty(&ctx.get(&format!("/agents/{}", segment(&agent.id))).await?))
}

#[derive(Deserialize)]
struct Create {
    agent_id: String,
    name: String,
    description: String,
    default_runtime: String,
    agent_input_json: String,
    protocol: String,
    acp_agent: Option<String>,
    brain_access: String,
    max_concurrency: Option<i64>,
    runner_id: Option<String>,
    pool_id: Option<String>,
    roles: String,
}

async fn create(ctx: Ctx, args: Create) -> Outcome {
    check_brain_access(Some(&args.brain_access))?;
    check_known("protocol", Some(&args.protocol), &PROTOCOLS)?;
    check_known("default_runtime", Some(&args.default_runtime), &RUNTIMES)?;
    let input = parsed_object("agent_input_json", &args.agent_input_json)?.unwrap_or_default();
    let runtime = args.default_runtime.as_str();
    let missing = |id: &Option<String>| id.as_deref().unwrap_or_default().is_empty();
    if runtime == "runner" && missing(&args.runner_id) {
        return say("default_runtime 'runner' needs runner_id (see the Runners panel).");
    }
    if runtime == "pool" && missing(&args.pool_id) {
        return say("default_runtime 'pool' needs pool_id (see list_runtime_pools).");
    }
    let id = &args.agent_id;
    if ctx.app.agents.find(&ctx.caller, id).await?.is_some() {
        return say(format!("Agent '{id}' already exists. Use update_agent to modify it."));
    }
    // Machines speak ACP, whatever was asked for.
    let acp = args.protocol == "acp" || matches!(runtime, "runner" | "pool");
    let body = json!({
        "id": id,
        "name": args.name,
        "description": args.description,
        "default_runtime": runtime,
        "agent_input": input,
        "protocol": if acp { "acp" } else { "http-poll" },
        "acp_agent": args.acp_agent.filter(|_| acp),
        "brain_access": args.brain_access,
        "max_concurrency": limit(args.max_concurrency)?,
        "runner_id": args.runner_id.filter(|_| runtime == "runner"),
        "pool_id": args.pool_id.filter(|_| runtime == "pool"),
        "roles": listed(&args.roles),
    });
    ctx.post("/agents", &body).await?;
    Ok(format!("Agent '{id}' created."))
}

#[derive(Deserialize)]
struct Update {
    agent_id: String,
    name: Option<String>,
    description: Option<String>,
    default_runtime: Option<String>,
    agent_input_json: Option<String>,
    protocol: Option<String>,
    acp_agent: Option<String>,
    addons_json: Option<String>,
    brain_access: Option<String>,
    max_concurrency: Option<i64>,
    runner_id: Option<String>,
    pool_id: Option<String>,
    roles: Option<String>,
}

/// What is left out stays as stored; an empty text clears a machine, a pool
/// or the agent on the other side.
async fn update(ctx: Ctx, args: Update) -> Outcome {
    check_brain_access(args.brain_access.as_deref())?;
    check_known("protocol", args.protocol.as_deref(), &PROTOCOLS)?;
    check_known("default_runtime", args.default_runtime.as_deref(), &RUNTIMES)?;
    let stored = resolve::agent(&ctx, &args.agent_id).await?;
    let id = stored.id.clone();
    if stored.builtin() {
        return say(format!(
            "Agent '{id}' is built into carrier and cannot be changed; create your own agent instead."
        ));
    }
    let kept = |given: Option<String>, stored: Option<String>| given.or(stored).filter(|text| !text.is_empty());
    let moved = |given: &Option<String>, stored: &Option<String>| {
        given.as_ref().is_some_and(|new| !new.is_empty() && Some(new) != stored.as_ref())
    };
    let new_machine = moved(&args.runner_id, &stored.runner_id) || moved(&args.pool_id, &stored.pool_id);
    let stored_runtime = json!(stored.default_runtime);
    let runtime = args.default_runtime.as_deref().or(stored_runtime.as_str()).unwrap_or("local").to_owned();
    let (runner_id, pool_id) = (kept(args.runner_id, stored.runner_id), kept(args.pool_id, stored.pool_id));
    if runtime == "runner" && runner_id.is_none() {
        return say("An agent with default_runtime 'runner' needs runner_id.");
    }
    if runtime == "pool" && pool_id.is_none() {
        return say("An agent with default_runtime 'pool' needs pool_id (see list_runtime_pools).");
    }
    let acp = match args.protocol.as_deref() {
        Some(protocol) => protocol == "acp",
        None => new_machine || stored.protocol == AgentProtocol::Acp,
    };
    let acp = acp || matches!(runtime.as_str(), "runner" | "pool");
    let input = match args.agent_input_json.as_deref() {
        Some(text) => json!(parsed_object("agent_input_json", text)?.unwrap_or_default()),
        None => json!(stored.agent_input),
    };
    let addons = match args.addons_json.as_deref() {
        Some(text) => match parsed("addons_json", text)? {
            addons @ Value::Array(_) => Some(addons),
            _ => return say("Invalid addons_json: expected a JSON array."),
        },
        None => None,
    };
    let mut body = json!({
        "name": args.name.unwrap_or(stored.name),
        "description": args.description.or(stored.description),
        "default_runtime": runtime,
        "agent_input": input,
        "image": stored.image,
        "helm_chart": stored.helm_chart,
        "helm_values": stored.helm_values,
        "addons": addons,
        "protocol": if acp { "acp" } else { "http-poll" },
        "acp_agent": kept(args.acp_agent, stored.acp_agent).filter(|_| acp && runtime != "pool"),
        "runner_id": runner_id,
        "pool_id": pool_id,
        "brain_access": args.brain_access,
        "roles": args.roles.as_deref().map(listed),
    });
    if args.max_concurrency.is_some() {
        body["max_concurrency"] = limit(args.max_concurrency)?;
    }
    let saved = ctx.put(&format!("/agents/{}", segment(&id)), &body).await;
    worded(saved, |why| if why.starts_with("invalid addons") { format!("Invalid addons_json: {why}") } else { why })?;
    Ok(format!("Agent '{id}' updated."))
}

/// By exact id: a deletion does not guess.
async fn delete(ctx: Ctx, args: Which) -> Outcome {
    let id = &args.agent_id;
    let Some(agent) = ctx.app.agents.find(&ctx.caller, id).await? else {
        return say(format!("Agent '{id}' not found. Use list_agents to see available agents."));
    };
    if agent.builtin {
        return say(format!("Agent '{id}' is built into carrier and cannot be deleted."));
    }
    ctx.delete(&format!("/agents/{}", segment(id))).await?;
    Ok(format!("Agent '{id}' deleted."))
}
