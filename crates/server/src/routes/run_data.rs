//! Files of a run: exported data and stored step outputs. A file is looked up
//! in what the run refers to, never by a key of the caller, so whoever sees
//! the run sees the file and nobody else.

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use carrier_core::model::{Caller, Run};
use carrier_core::{json, Error, Object, Value};
use carrier_steps::artifacts::{Delivery, Download};
use carrier_workflow::outputs::OutputRef;
use futures::TryStreamExt;

use super::run_view::{file_name, output_url};
use super::answer;
use crate::app::Services;
use crate::http::{ApiError, ApiResult, App, Param, Params, Routes, User};

pub fn routes() -> Routes {
    Routes::default()
        .get("/runs/{id}/data", manifest)
        .get("/runs/{id}/data/{artifact}", download)
        .get("/runs/{id}/outputs", outputs)
        .get("/runs/{id}/outputs/{name}", output)
}

/// The run, or `None` when the caller may not know of it.
async fn find_run(app: &Services, caller: &Caller, id: &str) -> Result<Option<Run>, Error> {
    match app.runs.get(caller, id).await {
        Err(Error::NotFound(_)) => Ok(None),
        found => found.map(Some),
    }
}

async fn manifest(State(app): App, User(caller): User, Param(id): Param<String>, params: Params) -> ApiResult {
    let results = params.flag("include_datasource")?.unwrap_or_default();
    let run = app.runs.get(&caller, &id).await?;
    answer(app.artifacts.manifest(&run, results).await?)
}

async fn download(
    State(app): App,
    User(caller): User,
    Param((id, artifact)): Param<(String, String)>,
) -> ApiResult<Response> {
    let missing = || Error::NotFound(format!("No data artifact '{artifact}' for run '{id}'"));
    let run = find_run(&app, &caller, &id).await?.ok_or_else(missing)?;
    let found = app.artifacts.find(&run, &artifact).await?.ok_or_else(missing)?;
    match app.artifacts.deliver(&found).await {
        Ok(Delivery::Redirect(url)) => {
            let url = HeaderValue::from_str(&url).map_err(Error::internal)?;
            Ok((StatusCode::FOUND, [(header::LOCATION, url)]).into_response())
        }
        Ok(Delivery::Stream(file)) => stream(file),
        Err(error) => Err(gone(error)),
    }
}

/// The file existed and its bytes are gone, which is another thing than no
/// such file.
fn gone(error: Error) -> ApiError {
    match error {
        Error::NotFound(why) => ApiError::status(StatusCode::GONE, why),
        other => other.into(),
    }
}

fn attachment(filename: &str) -> Result<HeaderValue, Error> {
    let safe = |c: char| if c.is_ascii_graphic() && !matches!(c, '"' | '\\') || c == ' ' { c } else { '_' };
    let name: String = filename.chars().map(safe).collect();
    HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).map_err(Error::internal)
}

fn stream(file: Download) -> ApiResult<Response> {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(file.content_type));
    headers.insert(header::CONTENT_DISPOSITION, attachment(&file.filename)?);
    headers.insert("x-data-truncated", HeaderValue::from_static(if file.truncated { "true" } else { "false" }));
    if let Some(length) = file.content_length {
        headers.insert(header::CONTENT_LENGTH, length.into());
    }
    Ok((headers, Body::from_stream(file.body)).into_response())
}

/// Every reference the run holds to a file of its own.
fn references(run: &Run) -> Vec<OutputRef> {
    let own = format!("runs/{}/", run.id);
    let outputs = run.step_outputs.values().filter_map(Value::as_object);
    let values = std::iter::once(&run.state).chain(outputs).flat_map(Object::values);
    values.filter_map(OutputRef::of).filter(|reference| reference.key.starts_with(&own)).collect()
}

async fn outputs(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    let run = app.runs.get(&caller, &id).await?;
    let mut files: Vec<(OutputRef, Vec<Value>)> = Vec::new();
    for reference in references(&run) {
        let field = json!({ "field": reference.field, "bytes": reference.bytes, "kind": reference.kind });
        match files.iter_mut().find(|(file, _)| file.key == reference.key) {
            Some((_, fields)) if fields.contains(&field) => {}
            Some((_, fields)) => fields.push(field),
            None => files.push((reference, vec![field])),
        }
    }
    let entry = |(file, fields): (OutputRef, Vec<Value>)| {
        json!({
            "name": file_name(&file),
            "key": file.key,
            "uri": file.uri,
            "fields": fields,
            "download_url": output_url(&run.id, &file),
        })
    };
    answer(json!({ "run_id": run.id, "outputs": files.into_iter().map(entry).collect::<Vec<_>>() }))
}

/// The Markdown file or, with `?field=`, one value of it as JSON.
async fn output(
    State(app): App,
    User(caller): User,
    Param((id, name)): Param<(String, String)>,
    params: Params,
) -> ApiResult<Response> {
    let missing = || Error::NotFound(format!("No stored output '{name}' for run '{id}'"));
    let run = find_run(&app, &caller, &id).await?.ok_or_else(missing)?;
    let file = references(&run).into_iter().find(|reference| file_name(reference) == name).ok_or_else(missing)?;
    let mut content = Vec::new();
    let mut chunks = app.blobs.read(&file.key).await.map_err(gone)?;
    while let Some(chunk) = chunks.try_next().await.map_err(gone)? {
        content.extend_from_slice(&chunk);
    }
    if let Some(field) = params.text("field") {
        // The file was read just now, so what fails here is the value.
        let mut wanted = file;
        wanted.field = field.to_owned();
        let value = app.outputs.value(&wanted).await;
        let value = value.map_err(|_| Error::NotFound(format!("'{name}' has no value '{field}'")))?;
        return Ok(answer(value)?.into_response());
    }
    let kind = HeaderValue::from_static("text/markdown; charset=utf-8");
    let headers = [(header::CONTENT_TYPE, kind), (header::CONTENT_DISPOSITION, attachment(&name)?)];
    Ok((headers, content).into_response())
}
