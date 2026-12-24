//! A management tool: a name, the permission it needs, and a function of
//! typed arguments.

use std::future::Future;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use carrier_core::model::{Caller, Permission};
use carrier_core::{Error, Object, Value};
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use futures::FutureExt;
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::app::Services;
use crate::http::{InProcess, Refused};
use crate::plugins::Links;

/// Who gave a tool to the caller. Decisions are attributed to it when no
/// person signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// `/mcp/management`.
    Mcp,
    /// The chat agent.
    Chat,
}

impl Surface {
    /// Source and name of a decision made by nobody in particular.
    pub fn approver(self) -> (&'static str, &'static str) {
        match self {
            Self::Mcp => ("mcp", "management-mcp"),
            Self::Chat => ("agent", "chat-agent"),
        }
    }
}

/// What a tool works with, for one call.
#[derive(Clone)]
pub struct Ctx {
    pub app: Arc<Services>,
    pub inside: InProcess,
    pub links: Arc<Links>,
    pub caller: Caller,
    pub surface: Surface,
}

/// Why a tool ended early.
#[derive(Debug, PartialEq)]
pub enum Stop {
    /// An answer like any other: the model reads the reason and goes on.
    Say(String),
    /// Something is broken; shown as a failed call.
    Failed(Error),
}

/// The text a tool answers with.
pub type Outcome<T = String> = Result<T, Stop>;

/// End with `text` as the answer.
pub fn say<T>(text: impl Into<String>) -> Outcome<T> {
    Err(Stop::Say(text.into()))
}

impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        match error {
            Error::Internal(_) | Error::Unavailable(_) | Error::Upstream(_) => Self::Failed(error),
            // Something in the arguments, which the text names.
            Error::Invalid(why) | Error::BadRequest(why) => Self::Say(why),
            refusal => Self::Say(format!("Refused: {refusal}")),
        }
    }
}

impl From<Refused> for Stop {
    fn from(refused: Refused) -> Self {
        let text = refused.text();
        match refused.status {
            StatusCode::SERVICE_UNAVAILABLE => Self::Failed(Error::Unavailable(text)),
            StatusCode::BAD_GATEWAY => Self::Failed(Error::Upstream(text)),
            status if status.is_server_error() => Self::Failed(Error::Internal(text)),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => Self::Say(text),
            _ => Self::Say(format!("Refused: {text}")),
        }
    }
}

/// `result`, with a refusal put in the words of `text`. What is broken stays
/// an error.
pub fn worded<T, E: Into<Stop> + Detail>(result: Result<T, E>, text: impl FnOnce(String) -> String) -> Outcome<T> {
    result.map_err(|error| {
        let detail = error.detail();
        match error.into() {
            Stop::Say(_) => Stop::Say(text(detail)),
            broken => broken,
        }
    })
}

/// The reason of an error, without anything before it.
pub trait Detail {
    fn detail(&self) -> String;
}

impl Detail for Error {
    fn detail(&self) -> String {
        self.to_string()
    }
}

impl Detail for Refused {
    fn detail(&self) -> String {
        self.text()
    }
}

impl Ctx {
    /// Call a route of the REST API. `path` starts after its prefix.
    pub async fn route(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value, Refused> {
        let path = format!("{}{path}", self.app.settings.app.api_prefix);
        self.inside.call(&self.caller, method, &path, body).await
    }

    pub async fn get(&self, path: &str) -> Result<Value, Refused> {
        self.route(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, Refused> {
        self.route(Method::POST, path, Some(body)).await
    }

    pub async fn put(&self, path: &str, body: &Value) -> Result<Value, Refused> {
        self.route(Method::PUT, path, Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value, Refused> {
        self.route(Method::DELETE, path, None).await
    }
}

/// `text`, an argument called `name`, as JSON.
pub fn parsed(name: &str, text: &str) -> Outcome<Value> {
    serde_json::from_str(text).map_err(|error| Stop::Say(format!("Invalid {name}: {error}")))
}

/// A time as the texts spell it: `2026-01-31T12:00:00.000000+00:00`.
pub fn iso(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
}

/// A boolean as the texts spell it.
pub fn spelled(value: bool) -> &'static str {
    if value {
        "True"
    } else {
        "False"
    }
}

/// Like [`parsed`] for an object. An empty text is none.
pub fn parsed_object(name: &str, text: &str) -> Outcome<Option<Object>> {
    if text.is_empty() {
        return Ok(None);
    }
    match parsed(name, text)? {
        Value::Object(fields) => Ok(Some(fields)),
        _ => say(format!("{name} must be a JSON object.")),
    }
}

type Handler = Box<dyn Fn(Ctx, Object) -> BoxFuture<'static, Outcome> + Send + Sync>;

/// One entry of the table of tools. There is no way to make one without
/// saying what it takes to use it.
pub struct Tool {
    pub name: &'static str,
    pub permission: Permission,
    run: Handler,
    /// The names of the arguments the handler takes.
    #[cfg(test)]
    pub fields: Vec<&'static str>,
}

/// For tools without arguments.
#[derive(Deserialize)]
pub struct Nothing {}

impl Tool {
    /// `handler` for callers with `permission`, which is checked before
    /// anything of the call is looked at.
    pub fn new<A, F, R>(name: &'static str, permission: Permission, handler: F) -> Self
    where
        A: DeserializeOwned,
        F: Fn(Ctx, A) -> R + Send + Sync + 'static,
        R: Future<Output = Outcome> + Send + 'static,
    {
        let run = move |ctx: Ctx, arguments: Object| match serde_path_to_error::deserialize(Value::Object(arguments)) {
            Ok(arguments) => handler(ctx, arguments).boxed(),
            Err(error) => {
                let error = Error::Invalid(format!("{}: {}", error.path(), error.inner()));
                std::future::ready(Err(Stop::Failed(error))).boxed()
            }
        };
        Self {
            name,
            permission,
            run: Box::new(run),
            #[cfg(test)]
            fields: super::tests::fields_of::<A>(),
        }
    }

    /// Run it with complete arguments.
    pub fn run(&self, ctx: Ctx, arguments: Object) -> BoxFuture<'static, Outcome> {
        (self.run)(ctx, arguments)
    }
}
