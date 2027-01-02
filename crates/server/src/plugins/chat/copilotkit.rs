//! `/copilotkit`: the remote endpoint of the CopilotKit SDK, as far as it
//! ever answered: what there is, and the actions on runs. Talking to an agent
//! through it always failed; the chat does that.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use carrier_core::interrupt::Decision;
use carrier_core::model::{Permission, Run};
use carrier_core::ports::StartRun;
use carrier_core::{json, Error, Result, Value};

use crate::app::{reviewer, Services};
use crate::http::{App, Routes, User};

/// Version of the SDK whose protocol this is.
const SDK_VERSION: &str = "0.1.97";

const AGENTS: [(&str, &str); 2] = [
    (
        "default",
        "Intelligent assistant that decides whether to reply directly or route the request to the appropriate workflow.",
    ),
    (
        "router",
        "Conversational assistant that explains the workflow platform and guides users through available workflows.",
    ),
];

struct Action {
    name: &'static str,
    description: &'static str,
    parameters: &'static [(&'static str, &'static str)],
}

const GRAPH: (&str, &str) = ("graph_id", "The workflow graph ID");
const RUN: (&str, &str) = ("thread_id", "The run thread ID");

const ACTIONS: [Action; 5] = [
    Action {
        name: "listGraphs",
        description: "List all available workflow graphs with their IDs, names, and descriptions.",
        parameters: &[],
    },
    Action {
        name: "startGraphRun",
        description: "Start a new run of a workflow graph.",
        parameters: &[GRAPH, ("request", "The user request / task description")],
    },
    Action { name: "getGraphRun", description: "Get the current status of a workflow run.", parameters: &[GRAPH, RUN] },
    Action {
        name: "approveGraphRun",
        description: "Approve a workflow run that is waiting for human approval.",
        parameters: &[GRAPH, RUN],
    },
    Action {
        name: "rejectGraphRun",
        description: "Reject a workflow run that is waiting for human approval.",
        parameters: &[GRAPH, RUN, ("reason", "Optional rejection reason")],
    },
];

pub fn routes() -> Routes {
    let methods = [
        (Method::GET, Permission::Read),
        (Method::OPTIONS, Permission::Read),
        (Method::POST, Permission::Write),
        (Method::PUT, Permission::Write),
        (Method::DELETE, Permission::Delete),
    ];
    let mut routes = Routes::default();
    for (method, permission) in methods {
        routes = routes.user(method.clone(), "/copilotkit", permission, root).user(
            method,
            "/copilotkit/{*path}",
            permission,
            below,
        );
    }
    routes
}

async fn root(State(app): App, User(caller): User, method: Method, body: Bytes) -> Response {
    let request = Request { app: &app, caller: &caller, body: serde_json::from_slice(&body).ok() };
    request.answer(&method, "").await
}

async fn below(State(app): App, User(caller): User, Path(path): Path<String>, method: Method, body: Bytes) -> Response {
    let request = Request { app: &app, caller: &caller, body: serde_json::from_slice(&body).ok() };
    request.answer(&method, &path).await
}

fn detail(status: StatusCode, text: &str) -> Response {
    (status, axum::Json(json!({ "detail": text }))).into_response()
}

fn failure(status: StatusCode, text: impl Into<String>) -> Response {
    (status, axum::Json(json!({ "error": text.into() }))).into_response()
}

fn info() -> Response {
    let parameter = |(name, description): &(&str, &str)| json!({ "name": name, "type": "string", "description": description, "required": true });
    let action = |action: &Action| {
        json!({
            "name": action.name,
            "description": action.description,
            "parameters": action.parameters.iter().map(parameter).collect::<Vec<_>>(),
        })
    };
    let agent = |(name, description): &(&str, &str)| json!({ "name": name, "description": description, "type": "langgraph_agui" });
    axum::Json(json!({
        "actions": ACTIONS.iter().map(action).collect::<Vec<_>>(),
        "agents": AGENTS.iter().map(agent).collect::<Vec<_>>(),
        "sdkVersion": SDK_VERSION,
    }))
    .into_response()
}

fn agent(name: &str) -> Response {
    if !AGENTS.iter().any(|(known, _)| *known == name) {
        return failure(StatusCode::NOT_FOUND, format!("Agent '{name}' not found."));
    }
    let why = "agents do not run through this endpoint; use the chat of the API (POST /chat)";
    failure(StatusCode::NOT_IMPLEMENTED, format!("Agent '{name}' failed to execute: {why}"))
}

/// The first segment of `rest` as far as it is a name.
fn name_in(rest: &str) -> Option<&str> {
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

struct Request<'a> {
    app: &'a Services,
    caller: &'a carrier_core::model::Caller,
    /// `None` as well when it is not JSON.
    body: Option<Value>,
}

impl Request<'_> {
    async fn answer(&self, method: &Method, path: &str) -> Response {
        let post = method == Method::POST;
        if path.is_empty() && (post || method == Method::GET) {
            return info();
        }
        if let Some(name) = path.strip_prefix("agent/").and_then(name_in).filter(|_| post) {
            return agent(name);
        }
        let Some(body) = self.body.as_ref().filter(|body| body.is_object()) else {
            return detail(StatusCode::BAD_REQUEST, "Request body is required");
        };
        if let Some(name) = path.strip_prefix("action/").and_then(name_in).filter(|_| post) {
            return self.execute(name, &body["arguments"]).await;
        }
        let name = body["name"].as_str();
        match (path, name) {
            _ if !post => detail(StatusCode::NOT_FOUND, "Not found"),
            ("info", _) => info(),
            ("actions/execute" | "agents/execute" | "agents/state", None) => {
                detail(StatusCode::BAD_REQUEST, "name is required")
            }
            ("actions/execute", Some(name)) => self.execute(name, &body["arguments"]).await,
            ("agents/execute" | "agents/state", Some(name)) => agent(name),
            _ => detail(StatusCode::NOT_FOUND, "Not found"),
        }
    }

    async fn execute(&self, name: &str, arguments: &Value) -> Response {
        if !ACTIONS.iter().any(|action| action.name == name) {
            return failure(StatusCode::NOT_FOUND, format!("Action '{name}' not found."));
        }
        match self.act(name, arguments).await {
            Ok(result) => axum::Json(json!({ "result": result })).into_response(),
            // Refusals are results, as clients of the actions know them.
            Err(Error::Internal(_)) => failure(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
            Err(Error::BadRequest(why)) => failure(StatusCode::INTERNAL_SERVER_ERROR, why),
            Err(refusal) => axum::Json(json!({ "result": { "error": refusal.to_string() } })).into_response(),
        }
    }

    async fn act(&self, name: &str, arguments: &Value) -> Result<Value> {
        let (app, caller) = (self.app, self.caller);
        let text = |field: &str| {
            let given = arguments[field].as_str().map(str::to_owned);
            given.ok_or_else(|| Error::BadRequest(format!("{name} needs the argument '{field}'")))
        };
        let run = match name {
            "listGraphs" => {
                let graphs = app.workflows.list(caller).await?;
                let graph = |w: &carrier_core::model::WorkflowDefinition| json!({ "id": w.id, "name": w.name, "description": w.description });
                return Ok(json!({ "graphs": graphs.iter().map(graph).collect::<Vec<_>>() }));
            }
            "startGraphRun" => {
                let (workflow_id, user_request) = (text("graph_id")?, text("request")?);
                app.runs.start_as(caller, StartRun { workflow_id, user_request, ..StartRun::default() }).await?
            }
            "getGraphRun" => app.runs.get(caller, &text("thread_id")?).await?,
            "approveGraphRun" => {
                let id = text("thread_id")?;
                if app.runs.get(caller, &id).await?.is_chat_work() {
                    let why = "only the user can approve work of a chat, there or on the page of the run";
                    return Err(Error::Forbidden(why.into()));
                }
                app.runs.approve(caller, &id, self.decision(None)).await?
            }
            _ => {
                let reason = arguments["reason"].as_str().filter(|reason| !reason.is_empty());
                app.runs.reject(caller, &text("thread_id")?, self.decision(reason)).await?
            }
        };
        let shown = |run: &Run| json!({ "graph_id": run.graph_id, "thread_id": run.id, "status": run.status });
        Ok(shown(&run))
    }

    fn decision(&self, reason: Option<&str>) -> Decision {
        let by = reviewer(self.caller);
        let known = |text: String| Some(text).filter(|text| !text.is_empty());
        Decision {
            approver_name: known(by.name),
            approver_id: known(by.id),
            // A model decided to call the tool.
            verified: false,
            reason: reason.map(str::to_owned),
            ..Decision::default()
        }
    }
}
