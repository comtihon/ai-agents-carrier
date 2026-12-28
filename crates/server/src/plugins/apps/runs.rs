//! What a connected app does with carrier: start a workflow, wait for what it
//! made of it.

use std::sync::Arc;
use std::time::Duration;

use carrier_agents::images::{self, ImageRef};
use carrier_core::model::{Caller, Run, RunStatus};
use carrier_core::ports::{AgentChoice, KeyValueStore, RunStarter, StartRun};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_workflow::outputs::OutputRef;
use serde::Deserialize;
use tokio::time::Instant;
use uuid::Uuid;

use super::service::AuthenticatedApp;
use crate::app::Services;

pub const MAX_WAIT: Duration = Duration::from_secs(25);
const LOOKS: Duration = Duration::from_millis(400);
const MAX_IMAGES: usize = 4;
const MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const INPUT: &str = "input";

#[derive(Deserialize)]
pub struct Image {
    mime: String,
    /// Base64.
    data: String,
}

#[derive(Deserialize)]
pub struct Order {
    workflow_id: String,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    /// What the run is called in lists.
    #[serde(default)]
    title: String,
    /// The state key `input` of the run.
    #[serde(default)]
    input: Object,
    #[serde(default)]
    images: Vec<Image>,
}

fn filled(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty())
}

pub async fn start(
    services: &Arc<Services>,
    values: &dyn KeyValueStore,
    app: &AuthenticatedApp,
    order: Order,
) -> Result<String> {
    if !app.workflows.contains(&order.workflow_id) {
        return Err(Error::Forbidden(format!("This app may not start workflow '{}'", order.workflow_id)));
    }
    let (agent_id, model) = (filled(order.agent_id), filled(order.model));
    if let Some(id) = agent_id.as_ref().filter(|id| !app.agents.contains(id)) {
        return Err(Error::Forbidden(format!("This app may not use agent '{id}'")));
    }
    if order.images.len() > MAX_IMAGES {
        return Err(Error::BadRequest(format!("at most {MAX_IMAGES} images can be sent")));
    }
    let mut input = order.input;
    input.shift_remove("images");
    let mut stored = Vec::new();
    for image in order.images {
        stored.push(images::store(values, &image.mime, image.data).await?);
    }
    if !stored.is_empty() {
        input.insert("images".into(), json!(stored));
    }
    let request = StartRun {
        // Whose run it is can be told from its id.
        run_id: Some(format!("{}-{}", app.id, Uuid::new_v4().simple())),
        workflow_id: order.workflow_id,
        user_request: Some(order.title).filter(|t| !t.is_empty()).unwrap_or_else(|| app.name.clone()),
        state: Object::from_iter([(INPUT.to_owned(), input.into())]),
        agent: Some(AgentChoice { agent_id, model }),
        ..StartRun::default()
    };
    let started = services.runs.start(request).await;
    if started.is_err() {
        forget(values, &stored).await;
    }
    started
}

async fn forget(values: &dyn KeyValueStore, stored: &[ImageRef]) {
    for image in stored {
        if let Err(error) = images::remove(values, image).await {
            tracing::warn!(%error, "a picture stays until it expires");
        }
    }
}

async fn find(services: &Arc<Services>, app: &AuthenticatedApp, id: &str) -> Result<Run> {
    let own = id.strip_prefix(app.id.as_str()).is_some_and(|rest| rest.starts_with('-'));
    let run = if own { services.run_store.get(id).await? } else { None };
    run.ok_or_else(|| Error::NotFound("Run not found".into()))
}

/// Whether nothing more happens unless a person in carrier does something. An
/// app has nobody there.
fn is_stuck(status: RunStatus) -> bool {
    matches!(status, RunStatus::WaitingApproval | RunStatus::WaitingAgent)
}

/// What the steps wrote. Values that carrier keeps in a file are read from it,
/// as an app cannot do that.
async fn output(services: &Services, run: &Run) -> Result<Object> {
    let own = |key: &&String| !key.starts_with('_') && !["request", INPUT, "error"].contains(&key.as_str());
    let files = format!("runs/{}/", run.id);
    let mut output = Object::new();
    let mut size = 0;
    for (key, value) in run.state.iter().filter(|(key, _)| own(key)) {
        // An agent could make up a reference to a file of another run.
        let value = match OutputRef::of(value).filter(|reference| reference.key.starts_with(&files)) {
            Some(reference) => {
                size += reference.bytes;
                if size > MAX_OUTPUT_BYTES {
                    return Err(Error::Invalid("The workflow wrote more than an app can get".into()));
                }
                services.outputs.value(&reference).await?
            }
            None => value.clone(),
        };
        output.insert(key.clone(), value);
    }
    Ok(output)
}

async fn shown(services: &Services, run: &Run) -> Result<Value> {
    let error = match run.status {
        RunStatus::Failed => Some(run.state.get("error").and_then(Value::as_str).unwrap_or("the workflow failed")),
        RunStatus::Cancelled | RunStatus::Rejected => Some("the run was stopped in carrier"),
        status if is_stuck(status) => Some("the workflow waits for a person in carrier"),
        _ => None,
    };
    let output = match run.status {
        RunStatus::Completed => Some(output(services, run).await?),
        _ => None,
    };
    Ok(json!({
        "run_id": run.id,
        "status": run.status,
        "finished": run.status.is_terminal() || is_stuck(run.status),
        "waiting_for": run.pause.as_ref().map(|pause| &pause.message),
        "output": output,
        "error": error,
    }))
}

/// The run once it has ended, or as it is after `wait`.
pub async fn look(
    services: &Arc<Services>,
    values: &dyn KeyValueStore,
    app: &AuthenticatedApp,
    id: &str,
    wait: Duration,
) -> Result<Value> {
    let until = Instant::now() + wait.min(MAX_WAIT);
    loop {
        let run = find(services, app, id).await?;
        let ended = run.status.is_terminal();
        if ended || is_stuck(run.status) || Instant::now() + LOOKS > until {
            if ended {
                let stored = run.state.get(INPUT).map(|input| input["images"].clone()).unwrap_or_default();
                forget(values, &serde_json::from_value::<Vec<ImageRef>>(stored).unwrap_or_default()).await;
            }
            return shown(services, &run).await;
        }
        tokio::time::sleep(LOOKS).await;
    }
}

pub async fn stop(services: &Arc<Services>, app: &AuthenticatedApp, id: &str) -> Result<()> {
    let run = find(services, app, id).await?;
    if !run.status.is_terminal() {
        services.runs.terminate(&Caller::System, id).await?;
    }
    Ok(())
}
