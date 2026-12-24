//! Events: Pub/Sub topics that start workflows.

use carrier_core::model::{Permission, ResourceKind};
use carrier_core::{json, Value};
use serde::Deserialize;

use super::resolve::{or, search, text, Found};
use super::tool::{parsed_object, say, Ctx, Nothing, Outcome, Tool};
use crate::http::segment;
use crate::plugins::python_json::dumps_unicode;

pub fn tools() -> Vec<Tool> {
    vec![
        Tool::new("list_events", Permission::Read, list),
        Tool::new("get_event", Permission::Read, get),
        Tool::new("create_event", Permission::Write, create),
        Tool::new("update_event", Permission::Write, update),
        Tool::new("delete_event", Permission::Delete, delete),
        // The name this had while events were data sources.
        Tool::new("create_pubsub_datasource", Permission::Write, create),
        Tool::new("list_pubsub_subscriptions", Permission::Read, subscriptions),
    ]
}

async fn all(ctx: &Ctx) -> Outcome<Vec<Value>> {
    match ctx.get("/events").await {
        Ok(Value::Array(events)) => Ok(events),
        Ok(_) => Ok(Vec::new()),
        Err(refused) if refused.is_no_route() => say("Event backend not configured."),
        Err(refused) => Err(refused.into()),
    }
}

async fn resolve(ctx: &Ctx, query: &str) -> Outcome<Value> {
    match search(all(ctx).await?, query, |event| (text(event, "id"), text(event, "name"))) {
        Found::One(event) => Ok(event),
        Found::Many(all) => say(format!("Ambiguous — multiple matches: {all}")),
        Found::None(all) => say(format!("Event '{query}' not found. Available: {}", or(&all, "none"))),
    }
}

async fn list(ctx: Ctx, _: Nothing) -> Outcome {
    let events = all(&ctx).await?;
    if events.is_empty() {
        return say("No events found.");
    }
    let line = |event: &Value| {
        let field = |name| text(event, name);
        format!(
            "- **{}** ({}): {} — topic: {}, subscription: {}",
            field("id"),
            or(field("name"), field("id")),
            or(field("description"), "(no description)"),
            or(field("topic"), "(unset)"),
            or(field("subscription"), "(created on first use)"),
        )
    };
    Ok(events.iter().map(line).collect::<Vec<_>>().join("\n"))
}

#[derive(Deserialize)]
struct Which {
    event_id: String,
}

async fn get(ctx: Ctx, args: Which) -> Outcome {
    let found = resolve(&ctx, &args.event_id).await?;
    let event = ctx.get(&format!("/events/{}", segment(text(&found, "id")))).await?;
    let field = |name| text(&event, name);
    let schema = match event["event_schema"].as_object().filter(|schema| !schema.is_empty()) {
        Some(schema) => dumps_unicode(&json!(schema)),
        None => "(none — every message is accepted)".into(),
    };
    Ok([
        format!("Event: {}", field("id")),
        format!("Name: {}", or(field("name"), "(unnamed)")),
        format!("Topic: {}", or(field("topic"), "(unset)")),
        format!("Subscription: {}", or(field("subscription"), "(created on first use)")),
        format!("Project: {}", or(field("project_id"), "(backend default)")),
        format!("Description: {}", or(field("description"), "(none)")),
        format!("Schema: {schema}"),
    ]
    .join("\n"))
}

#[derive(Deserialize)]
struct Create {
    #[serde(alias = "source_id")]
    event_id: String,
    name: String,
    topic: String,
    event_schema_json: String,
    subscription: String,
    project_id: String,
    description: String,
}

async fn create(ctx: Ctx, new: Create) -> Outcome {
    let id = &new.event_id;
    if new.topic.trim().is_empty() {
        return say("An event needs a topic.");
    }
    let schema = parsed_object("event_schema_json", &new.event_schema_json)?;
    let known = all(&ctx).await?;
    if known.iter().any(|event| text(event, "id") == *id) {
        return say(format!("Event '{id}' already exists. Use update_event to modify it."));
    }
    if let Some(clash) = known.iter().find(|event| !new.name.is_empty() && text(event, "name") == new.name) {
        return say(format!(
            "An event named '{}' already exists (id '{}'). Pick another name, or use update_event to change that one.",
            new.name,
            text(clash, "id")
        ));
    }
    let body = json!({
        "id": id,
        "name": new.name,
        "description": new.description,
        "topic": new.topic.trim(),
        "subscription": new.subscription.trim(),
        "project_id": new.project_id.trim(),
        "event_schema": schema,
    });
    ctx.post("/events", &body).await?;
    let subscription = match new.subscription.as_str() {
        "" => " (subscription created on first use).".to_owned(),
        name => format!(" using subscription '{name}'."),
    };
    Ok(format!("Event '{id}' created for topic '{}'{subscription}", new.topic))
}

#[derive(Deserialize)]
struct Update {
    event_id: String,
    name: Option<String>,
    description: Option<String>,
    topic: Option<String>,
    subscription: Option<String>,
    project_id: Option<String>,
    event_schema_json: String,
}

async fn update(ctx: Ctx, args: Update) -> Outcome {
    let event = resolve(&ctx, &args.event_id).await?;
    let id = text(&event, "id");
    let schema = parsed_object("event_schema_json", &args.event_schema_json)?;
    let trimmed = |text: Option<String>| text.map(|text| text.trim().to_owned());
    let topic = trimmed(args.topic);
    if topic.as_deref().unwrap_or(text(&event, "topic")).is_empty() {
        return say("An event needs a topic.");
    }
    let body = json!({
        "name": args.name,
        "description": args.description,
        "topic": topic,
        "subscription": trimmed(args.subscription),
        "project_id": trimmed(args.project_id),
        "event_schema": schema,
    });
    ctx.put(&format!("/events/{}", segment(id)), &body).await?;
    Ok(format!("Event '{id}' updated."))
}

/// Steps that name it stop resolving.
async fn delete(ctx: Ctx, args: Which) -> Outcome {
    let event = resolve(&ctx, &args.event_id).await?;
    let id = text(&event, "id");
    ctx.delete(&format!("/events/{}", segment(id))).await?;
    Ok(format!("Event '{id}' deleted."))
}

/// Of the workflows the caller may know of.
async fn subscriptions(ctx: Ctx, _: Nothing) -> Outcome {
    let Some(subscriber) = ctx.links.subscriber.get() else {
        return say("Pub/Sub triggers are disabled (PUBSUB_ENABLED is false).");
    };
    let hidden = ctx.app.catalog.hidden_ids(&ctx.caller, ResourceKind::Workflow).await?;
    let mut lines = Vec::new();
    for (subscription, triggers) in subscriber.subscriptions().await {
        let shown = triggers.into_iter().filter(|key| {
            !hidden.iter().any(|id| key.strip_prefix(id.as_str()).is_some_and(|rest| rest.starts_with(':')))
        });
        lines.extend(shown.map(|key| format!("- **{key}** → {subscription}")));
    }
    lines.sort();
    if lines.is_empty() {
        return say("No Pub/Sub trigger is currently subscribed.");
    }
    Ok(lines.join("\n"))
}
