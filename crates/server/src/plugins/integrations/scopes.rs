//! Where gbrain and Sentry are configured, for their step types and default
//! workflows.

use std::sync::Arc;

use async_trait::async_trait;
use carrier_auth::directory::Directory;
use carrier_core::{json, Object, Result, Value};
use carrier_integrations::gbrain::{Brain, Brains, ServerJobs, STEP_TYPES};
use carrier_integrations::sentry::Sentry;
use carrier_workflow::packs::{IntegrationScopes, GLOBAL};

/// Sentry is configured once for the whole carrier. Its steps are built in, so
/// it lists none.
pub(super) struct SentryScopes(pub Arc<Sentry>);

#[async_trait]
impl IntegrationScopes for SentryScopes {
    fn name(&self) -> &str {
        "sentry"
    }

    fn label(&self) -> &str {
        "Sentry"
    }

    async fn active_scope(&self, _: Option<&str>) -> Result<Option<String>> {
        // Settings that cannot be read count as none.
        Ok(self.0.client().await.is_ok().then(|| GLOBAL.to_owned()))
    }

    async fn configured_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        match team_id {
            Some(_) => Ok(None),
            None => self.active_scope(None).await,
        }
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        Ok(self.active_scope(None).await?.into_iter().collect())
    }
}

/// A global brain, and one for each team that has its own.
pub(super) struct BrainScopes {
    pub jobs: Arc<ServerJobs>,
    pub directory: Arc<Directory>,
}

impl BrainScopes {
    fn brains(&self) -> &Brains {
        self.jobs.brains()
    }
}

async fn usable(brain: &Brain) -> Option<String> {
    brain.client().await.is_ok().then(|| brain.id().to_owned())
}

#[async_trait]
impl IntegrationScopes for BrainScopes {
    fn name(&self) -> &str {
        "gbrain"
    }

    fn label(&self) -> &str {
        "gbrain"
    }

    fn step_types(&self) -> &'static [&'static str] {
        &STEP_TYPES
    }

    fn step_details(&self, step_type: &str) -> Object {
        details(step_type).as_object().cloned().unwrap_or_default()
    }

    async fn active_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        Ok(usable(&*self.brains().resolve(team_id).await).await)
    }

    async fn configured_scope(&self, team_id: Option<&str>) -> Result<Option<String>> {
        match team_id {
            Some(team) => Ok(usable(&*self.brains().team(team).await).await),
            None => Ok(usable(self.brains().global()).await),
        }
    }

    async fn all_scopes(&self) -> Result<Vec<String>> {
        let mut scopes: Vec<String> = usable(self.brains().global()).await.into_iter().collect();
        for team in self.directory.teams().await? {
            // A team without a brain resolves to the global one.
            let brain = self.brains().resolve(Some(&team.id)).await;
            if brain.id() == team.id {
                scopes.extend(usable(&brain).await);
            }
        }
        Ok(scopes)
    }

    async fn server_of(&self, scope: &str) -> Result<Option<String>> {
        Ok(match scope {
            GLOBAL => self.brains().global().server().await,
            team => self.brains().team(team).await.server().await,
        })
    }

    async fn prepare(&self) -> Result<()> {
        self.jobs.settle().await
    }

    fn team_hint(&self) -> String {
        "configure the team's brain, or omit team_id for the global one".into()
    }
}

/// The editor draws a form from these.
fn details(step_type: &str) -> Value {
    let field = |name: &str, kind: &str, required: bool| json!({ "name": name, "kind": kind, "required": required });
    let with = |mut field: Value, more: Value| {
        if let (Some(field), Value::Object(more)) = (field.as_object_mut(), more) {
            field.extend(more);
        }
        field
    };
    let brain = with(
        field("brain", "string", false),
        json!({ "description": "'team' (default: the workflow's team brain, else the global one), 'global', the \
                                workflow's team id, or 'server' for a server-wide phase: a brain on the same gbrain \
                                server that its job is enabled for" }),
    );
    let output_key = with(
        field("output_key", "string", false),
        json!({ "description": "State key of the result (default: the step id)" }),
    );
    match step_type {
        "gbrain_events" => json!({
            "description": "Starts one run per gbrain outbox event (source changed, ingest received, facts pending, \
                            embed backlog, GitHub webhook).",
            "fields": [
                brain,
                with(field("types", "string[]", false), json!({ "options": [
                    "source_changed", "ingest_received", "github_webhook", "facts_pending", "embed_backlog",
                ]})),
                with(field("poll_interval_s", "number", false), json!({ "default": 60 })),
                with(field("start_from", "string", false),
                    json!({ "default": "latest", "options": ["latest", "earliest"] })),
                with(field("output_key", "string", false), json!({ "default": "gbrain_event" })),
            ],
        }),
        "gbrain_maintenance" => json!({
            "description": "Runs one inline maintenance phase in bounded batches until gbrain reports it done.",
            "fields": [
                brain,
                field("phase", "string", true),
                field("source_id", "string", false),
                field("max_items", "number", false),
                field("max_usd_per_batch", "number", false),
                field("max_usd", "number", false),
                with(field("max_batches", "number", false), json!({ "default": 50 })),
                with(field("until_done", "boolean", false), json!({ "default": true })),
                with(field("dry_run", "boolean", false), json!({ "default": false })),
                output_key,
            ],
        }),
        "gbrain_call" => json!({
            "description": "Calls one allowed gbrain operation (plan_maintenance, submit_maintenance_result, \
                            list_events, read operations).",
            "fields": [
                brain,
                field("operation", "string", true),
                field("arguments", "object", false),
                output_key,
            ],
        }),
        "gbrain_next_item" => json!({
            "description": "Walks a maintenance plan's items one per visit (loop head of an agentic maintenance \
                            workflow).",
            "fields": [
                with(field("items", "string", true),
                    json!({ "description": "A placeholder naming the item list, e.g. {plan.result.items}" })),
                with(field("max_usd", "number", false),
                    json!({ "description": "Budget: stop before an item whose max_usd would exceed it" })),
                output_key,
            ],
        }),
        _ => Value::Null,
    }
}
