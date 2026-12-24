//! Definitions by what a person calls them: an id, a name, a part of either.

use carrier_auth::access::Scoped;
use carrier_core::model::{AgentDefinition, Owned, WorkflowDefinition};
use carrier_core::Value;
use carrier_steps::scripts::ScriptDefinition;

use super::tool::{say, Ctx, Outcome};

/// What was found, or what there is instead.
pub enum Found<T> {
    One(T),
    /// More than one, as `id (name)`.
    Many(String),
    /// None; everything there is, as `id (name)`.
    None(String),
}

/// By exact id, else by name, else by a part of either.
pub fn search<T>(mut items: Vec<T>, query: &str, name: impl Fn(&T) -> (&str, &str)) -> Found<T> {
    let wanted = query.to_lowercase();
    let parts = |item: &T| {
        let (id, name) = name(item);
        [id.to_lowercase(), name.to_lowercase()]
    };
    let listed = |items: &mut dyn Iterator<Item = &T>| {
        let label = |item: &T| {
            let (id, name) = name(item);
            format!("{id} ({name})")
        };
        items.map(label).collect::<Vec<_>>().join(", ")
    };
    let exact = items.iter().position(|item| name(item).0 == query);
    let mut at = exact.or_else(|| items.iter().position(|item| parts(item)[1] == wanted));
    if at.is_none() {
        let similar = |item: &T| parts(item).iter().any(|part| part.contains(&wanted));
        let mut matches = (0..items.len()).filter(|index| similar(&items[*index]));
        at = matches.next();
        if matches.next().is_some() {
            return Found::Many(listed(&mut items.iter().filter(|item| similar(item))));
        }
    }
    match at {
        Some(at) => Found::One(items.swap_remove(at)),
        None => Found::None(listed(&mut items.iter())),
    }
}

fn available(listed: String) -> String {
    if listed.is_empty() {
        "none".into()
    } else {
        listed
    }
}

async fn all<T: Owned>(ctx: &Ctx, of: &Scoped<T>) -> Outcome<Vec<T>> {
    Ok(of.list(&ctx.caller).await?)
}

pub async fn workflow(ctx: &Ctx, query: &str) -> Outcome<WorkflowDefinition> {
    match search(all(ctx, &ctx.app.workflows).await?, query, |w| (&w.id, &w.name)) {
        Found::One(workflow) => Ok(workflow),
        Found::Many(all) => say(format!("Ambiguous — multiple matches: {all}")),
        Found::None(all) => say(format!("Workflow '{query}' not found. Available: {}", available(all))),
    }
}

pub async fn agent(ctx: &Ctx, query: &str) -> Outcome<AgentDefinition> {
    match search(all(ctx, &ctx.app.agents).await?, query, |a| (&a.id, &a.name)) {
        Found::One(agent) => Ok(agent),
        Found::Many(all) => say(format!("Ambiguous — multiple matches: {all}")),
        Found::None(all) => say(format!("No agent found matching '{query}'. Available: {all}")),
    }
}

/// By id or name only.
pub async fn script(ctx: &Ctx, query: &str) -> Outcome<ScriptDefinition> {
    let scripts = &ctx.app.scripts;
    let found = match scripts.find(&ctx.caller, query).await? {
        Some(script) => Some(script),
        None => scripts.find_by_name(&ctx.caller, query).await?,
    };
    found.map_or_else(|| say(format!("Script '{query}' not found.")), Ok)
}

/// The text of a field of a JSON answer; empty when it has none.
pub fn text<'v>(item: &'v Value, field: &str) -> &'v str {
    item[field].as_str().unwrap_or_default()
}

/// `text`, or `other` when there is none.
pub fn or<'t>(text: &'t str, other: &'t str) -> &'t str {
    if text.is_empty() {
        other
    } else {
        text
    }
}
