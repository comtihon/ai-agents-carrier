use axum::extract::multipart::MultipartError;
use axum::extract::{Multipart, State};
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use carrier_core::model::Permission;
use carrier_core::{Object, Value};
use carrier_datasources::model::SourceKind;
use carrier_datasources::service::{
    CompileReply, CompileRequest, CreateSource, PreviewInput, SheetProbeRequest, TrialRequest, UpdateSource,
};
use serde::Deserialize;

use super::{answer, wants_summary};
use crate::http::{ApiError, ApiResult, App, Json, Param, Params, Routes, User, Violation};

type Binding = Param<(String, String)>;

/// Largest specification file the data source service parses.
const MAX_SPEC_BYTES: usize = 8 * 1024 * 1024;

/// Room for the form around an uploaded specification. The size of the file
/// itself is checked by the handler, which can say what is wrong.
const UPLOAD_BYTES: usize = 2 * MAX_SPEC_BYTES;

pub fn routes() -> Routes {
    let binding = "/datasources/{id}/bindings/{name}";
    Routes::default()
        .get("/datasources", list)
        .post("/datasources", create)
        .post("/datasources/probe", probe)
        .post("/datasources/google/resolve", resolve_file)
        .get("/datasources/google/sheets-template", sheets_template)
        .post("/datasources/google/probe-sheet", probe_sheet)
        .post("/datasources/schema/fetch", fetch_schema)
        .user_with_limit(Method::POST, "/datasources/schema/upload", Permission::Write, UPLOAD_BYTES, upload_schema)
        .post("/datasources/try-operation", try_operation)
        .get("/datasources/{id}", get)
        .put("/datasources/{id}", update)
        .delete("/datasources/{id}", delete)
        .get("/datasources/{id}/bindings", bindings)
        .post("/datasources/{id}/bindings", create_binding)
        .put(binding, update_binding)
        .delete(binding, delete_binding)
        .post(&format!("{binding}/preview"), preview)
        .post(&format!("{binding}/compile"), compile)
        .get(&format!("{binding}/code"), code)
        .put(&format!("{binding}/code"), edit_code)
        .post(&format!("{binding}/activate"), activate)
        .post(&format!("{binding}/retest"), retest)
        .post(&format!("{binding}/stale"), mark_stale)
        .merge(super::grants::routes("/datasources", |app| app.sources.scoped()))
}

async fn list(State(app): App, User(caller): User, params: Params) -> ApiResult {
    let workflow_id = params.text("workflow_id");
    if wants_summary(&params)? {
        return answer(app.sources.summaries(&caller, workflow_id).await?);
    }
    answer(app.sources.list(&caller, workflow_id).await?)
}

async fn create(State(app): App, User(caller): User, Json(body): Json<CreateSource>) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::CREATED, answer(app.sources.create(&caller, body).await?)?))
}

async fn get(State(app): App, User(caller): User, Param(id): Param<String>, params: Params) -> ApiResult {
    answer(app.sources.get(&caller, &id, params.text("workflow_id")).await?)
}

async fn update(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<UpdateSource>,
) -> ApiResult {
    answer(app.sources.update(&caller, &id, body).await?)
}

async fn delete(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult<StatusCode> {
    app.sources.delete(&caller, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ProbeRequest {
    base_url: String,
    #[serde(default)]
    kind: SourceKind,
    #[serde(default)]
    auth: Option<Value>,
}

async fn probe(State(app): App, Json(body): Json<ProbeRequest>) -> ApiResult {
    answer(app.sources.probe(&body.base_url, body.kind, body.auth.as_ref()).await?)
}

#[derive(Deserialize)]
struct FileRequest {
    /// A Drive URL or a file id.
    #[serde(rename = "ref")]
    reference: String,
}

async fn resolve_file(State(app): App, Json(body): Json<FileRequest>) -> ApiResult {
    answer(app.sources.resolve_google_file(&body.reference).await)
}

async fn sheets_template(State(app): App) -> ApiResult {
    answer(app.sources.sheets_template())
}

async fn probe_sheet(State(app): App, User(caller): User, Json(body): Json<SheetProbeRequest>) -> ApiResult {
    answer(app.sources.probe_sheet(&caller, &body).await?)
}

#[derive(Deserialize)]
struct SchemaRequest {
    schema_url: String,
    #[serde(default)]
    kind: SourceKind,
    #[serde(default)]
    auth: Option<Value>,
}

async fn fetch_schema(State(app): App, Json(body): Json<SchemaRequest>) -> ApiResult {
    answer(app.sources.fetch_schema(&body.schema_url, body.kind, body.auth.as_ref()).await?)
}

fn too_large() -> ApiError {
    let limit = MAX_SPEC_BYTES / (1024 * 1024);
    ApiError::status(StatusCode::PAYLOAD_TOO_LARGE, format!("Specification is larger than {limit} MB"))
}

fn upload_failed(error: MultipartError) -> ApiError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return too_large();
    }
    ApiError::status(error.status(), error.body_text())
}

/// The form field `kind` is accepted and ignored: the document says what it is.
async fn upload_schema(
    State(app): App,
    form: Result<Multipart, axum::extract::multipart::MultipartRejection>,
) -> ApiResult {
    let missing = || {
        let loc = vec!["body".into(), "file".into()];
        ApiError::from(Violation { kind: "missing", loc, msg: "Field required".into(), input: Value::Null })
    };
    let mut form = form.map_err(|_| missing())?;
    while let Some(field) = form.next_field().await.map_err(upload_failed)? {
        if field.name() != Some("file") {
            continue;
        }
        let filename = field.file_name().map(str::to_owned);
        let content = field.bytes().await.map_err(upload_failed)?;
        if content.len() > MAX_SPEC_BYTES {
            return Err(too_large());
        }
        return answer(app.sources.parse_schema(&content, filename.as_deref())?);
    }
    Err(missing())
}

async fn try_operation(State(app): App, User(caller): User, Json(body): Json<TrialRequest>) -> ApiResult {
    answer(app.sources.try_operation(&caller, body).await?)
}

#[derive(Deserialize)]
struct BindingRequest {
    binding: Object,
}

async fn bindings(State(app): App, User(caller): User, Param(id): Param<String>) -> ApiResult {
    answer(app.sources.bindings(&caller, &id).await?)
}

async fn create_binding(
    State(app): App,
    User(caller): User,
    Param(id): Param<String>,
    Json(body): Json<BindingRequest>,
) -> ApiResult<impl IntoResponse> {
    let saved = app.sources.create_binding(&caller, &id, &body.binding.into()).await?;
    Ok((StatusCode::CREATED, answer(saved)?))
}

async fn update_binding(
    State(app): App,
    User(caller): User,
    Param((id, name)): Binding,
    Json(body): Json<BindingRequest>,
) -> ApiResult {
    answer(app.sources.update_binding(&caller, &id, &name, &body.binding.into()).await?)
}

async fn delete_binding(State(app): App, User(caller): User, Param((id, name)): Binding) -> ApiResult<StatusCode> {
    app.sources.delete_binding(&caller, &id, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn preview(
    State(app): App,
    User(caller): User,
    Param((id, name)): Binding,
    Json(body): Json<PreviewInput>,
) -> ApiResult {
    answer(app.sources.preview_binding(&caller, &id, &name, body).await?)
}

/// Code that could not be generated is a 422 with the whole reply as detail.
async fn compile(
    State(app): App,
    User(caller): User,
    Param((id, name)): Binding,
    Json(body): Json<CompileRequest>,
) -> ApiResult {
    let reply = app.sources.compile(&caller, &id, &name, body).await?;
    let failed = matches!(reply, CompileReply::Error { .. });
    let axum::Json(reply) = answer(reply)?;
    if failed {
        return Err(ApiError::Detail(StatusCode::UNPROCESSABLE_ENTITY, reply));
    }
    Ok(axum::Json(reply))
}

async fn code(State(app): App, User(caller): User, Param((id, name)): Binding) -> ApiResult {
    answer(app.sources.code(&caller, &id, &name).await?)
}

#[derive(Deserialize)]
struct CodeRequest {
    code: String,
    #[serde(default)]
    params: Object,
}

async fn edit_code(
    State(app): App,
    User(caller): User,
    Param((id, name)): Binding,
    Json(body): Json<CodeRequest>,
) -> ApiResult {
    answer(app.sources.edit_code(&caller, &id, &name, &body.code, &body.params).await?)
}

async fn activate(State(app): App, User(caller): User, Param((id, name)): Binding) -> ApiResult {
    answer(app.sources.activate(&caller, &id, &name).await?)
}

async fn retest(State(app): App, User(caller): User, Param((id, name)): Binding) -> ApiResult {
    answer(app.sources.retest(&caller, &id, &name).await?)
}

#[derive(Deserialize)]
struct StaleRequest {
    #[serde(default)]
    reason: String,
}

async fn mark_stale(
    State(app): App,
    User(caller): User,
    Param((id, name)): Binding,
    Json(body): Json<StaleRequest>,
) -> ApiResult {
    answer(app.sources.mark_stale(&caller, &id, &name, &body.reason).await?)
}
