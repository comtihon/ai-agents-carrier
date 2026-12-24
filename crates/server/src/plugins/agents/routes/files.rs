//! Files an agent with an S3 addon left in its bucket for one run.

use std::time::Duration;

use axum::extract::State;
use carrier_core::model::{AgentAddon, Caller};
use carrier_core::ports::SignedMethod;
use carrier_core::{json, Error, Result, Value};
use carrier_net::gcp::CLOUD_PLATFORM;
use carrier_store::blob::SignRequest;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{answer, AgentApi, Agents};
use crate::app::Services;
use crate::http::{ApiResult, App, Param, Params, Routes, User};

const URL_TTL: Duration = Duration::from_secs(900);
const STORAGE: &str = "https://storage.googleapis.com/storage/v1/b";

pub fn routes() -> Routes {
    Routes::default().get("/agents/{id}/s3/files", files).get("/agents/{id}/s3/download", download)
}

/// The bucket and the path below which the files of a run are.
async fn place(app: &Services, caller: &Caller, agent_id: &str, run_id: &str) -> Result<(String, String)> {
    let agent = app.agents.get(caller, agent_id).await?;
    let addon = agent.addons.iter().find_map(|addon| match addon {
        AgentAddon::S3 { bucket, path, .. } => Some((bucket, path)),
        _ => None,
    });
    let (bucket, path) = addon.ok_or_else(|| Error::NotFound(format!("Agent '{agent_id}' has no S3 addon")))?;
    let run = app.runs.get(caller, run_id).await.map_err(|error| match error {
        Error::NotFound(_) => Error::NotFound(format!("Run '{run_id}' not found")),
        other => other,
    })?;
    let project = run.state.get("project_id").and_then(Value::as_str).unwrap_or_default();
    // What agents know as the workflow's id in a path is the id of the run.
    Ok((bucket.clone(), path.replace("{workflow_id}", &run.id).replace("{project_id}", project)))
}

/// An object as the Cloud Storage JSON API describes it.
#[derive(Deserialize)]
struct Stored {
    name: String,
    /// A number written as text.
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    updated: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    #[serde(default)]
    items: Vec<Stored>,
    #[serde(default)]
    next_page_token: Option<String>,
}

impl AgentApi {
    /// Objects of `bucket` whose names begin with `prefix`.
    async fn objects(&self, bucket: &str, prefix: &str) -> Result<Vec<Stored>> {
        let google = self.google.as_ref();
        let google =
            google.ok_or_else(|| Error::Unavailable("carrier has no Google identity to read buckets with".into()))?;
        let bucket: String = url::form_urlencoded::byte_serialize(bucket.as_bytes()).collect();
        let url = format!("{STORAGE}/{bucket}/o");
        let failed = |why: String| Error::Upstream(format!("listing gs://{bucket}/{prefix} failed: {why}"));
        let (mut found, mut next) = (Vec::new(), None::<String>);
        loop {
            let token = google.tokens.token(&[CLOUD_PLATFORM]).await?;
            let mut query = vec![("prefix", prefix), ("fields", "items(name,size,updated),nextPageToken")];
            query.extend(next.as_deref().map(|page| ("pageToken", page)));
            let request = self.trusted.request(reqwest::Method::GET, &url).bearer_auth(token).query(&query);
            let answered = request.send().await.map_err(|error| failed(error.to_string()))?;
            if !answered.status().is_success() {
                return Err(failed(format!("HTTP {}", answered.status().as_u16())));
            }
            let page: Page = answered.json().await.map_err(|error| failed(error.to_string()))?;
            found.extend(page.items);
            next = page.next_page_token;
            if next.is_none() {
                return Ok(found);
            }
        }
    }
}

async fn files(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
    params: Params,
) -> ApiResult {
    let (bucket, path) = place(&app, &caller, &id, params.required("run_id")?).await?;
    // Without a path it would be the whole bucket.
    let found = if path.trim().is_empty() { Vec::new() } else { api.objects(&bucket, &path).await? };
    let entry = |object: Stored| {
        json!({
            "name": object.name.rsplit('/').next(),
            "path": object.name,
            "size": object.size.and_then(|size| size.parse::<u64>().ok()),
            "updated": object.updated,
        })
    };
    let files: Vec<_> = found.into_iter().map(entry).collect();
    answer(json!({ "bucket": bucket, "path": path, "files": files }))
}

async fn download(
    State(app): App,
    axum::Extension(api): Agents,
    User(caller): User,
    Param(id): Param<String>,
    params: Params,
) -> ApiResult {
    let (run_id, file) = (params.required("run_id")?, params.required("file_path")?);
    let (bucket, path) = place(&app, &caller, &id, run_id).await?;
    if path.is_empty() {
        return Err(Error::BadRequest("resolved path is empty; cannot validate file_path".into()).into());
    }
    if !file.starts_with(&path) {
        return Err(Error::BadRequest("file_path is outside the allowed prefix".into()).into());
    }
    if !api.objects(&bucket, file).await?.iter().any(|object| object.name == file) {
        return Err(Error::NotFound(format!("File '{file}' not found")).into());
    }
    let signer = api.signer.as_ref();
    let signer = signer.ok_or_else(|| Error::Unavailable("carrier's Google identity cannot sign URLs".into()))?;
    let request = SignRequest {
        bucket: &bucket,
        object: file,
        method: SignedMethod::Get,
        ttl: URL_TTL,
        content_type: None,
        filename: None,
    };
    answer(json!({ "url": signer.sign(&request).await?, "expires_in": URL_TTL.as_secs() }))
}
