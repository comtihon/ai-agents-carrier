use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carrier_core::ports::ServiceIdentity;
use carrier_core::step::{BuildContext, MovedOutput, Step, StepType, StepTypeInfo, Traits};
use carrier_core::{json, Error, Object, Result, Value};
use carrier_graph::{Node, NodeContext, NodeError};
use carrier_net::mask::mask_text;
use carrier_net::HttpClient;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::Method;
use serde::Deserialize;

use crate::outcome::{Outcome, Output};
use crate::{fields, template};

const TIMEOUT: Duration = Duration::from_secs(60);

/// `http_call`: one outbound HTTP request, under the egress policy.
pub struct HttpCall {
    http: HttpClient,
    identity: Option<Arc<dyn ServiceIdentity>>,
}

impl HttpCall {
    pub fn new(http: HttpClient, identity: Option<Arc<dyn ServiceIdentity>>) -> Self {
        Self { http, identity }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verb {
    #[default]
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
}

impl Verb {
    fn method(self) -> Method {
        match self {
            Self::Get => Method::GET,
            Self::Post => Method::POST,
            Self::Put => Method::PUT,
            Self::Patch => Method::PATCH,
            Self::Delete => Method::DELETE,
            Self::Head => Method::HEAD,
        }
    }

    fn sends_body(self) -> bool {
        matches!(self, Self::Post | Self::Put | Self::Patch)
    }
}

/// An unknown mode fails the build, so a typo never sends a request without
/// the credential its author expects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Auth {
    #[default]
    None,
    ServiceIdentity,
}

#[derive(Debug, Deserialize)]
struct Config {
    url: String,
    #[serde(default, deserialize_with = "fields::keyword")]
    method: Verb,
    #[serde(default, deserialize_with = "fields::object")]
    headers: Object,
    #[serde(default)]
    body: Value,
    #[serde(default, deserialize_with = "fields::keyword")]
    auth: Auth,
    #[serde(default, deserialize_with = "fields::text")]
    auth_identity: Option<String>,
    /// An answer of 400 or more is a result like any other.
    #[serde(default, deserialize_with = "fields::flag")]
    ignore_http_errors: bool,
    /// Every failure, such an answer included.
    #[serde(default, deserialize_with = "fields::flag")]
    ignore_errors: bool,
}

#[async_trait]
impl StepType for HttpCall {
    fn info(&self) -> StepTypeInfo {
        StepTypeInfo { name: "http_call", label: "HTTP Call", integration: None, trigger: false }
    }

    fn moved_output(&self, step: &Step) -> Option<MovedOutput> {
        let config: Config = step.parse().ok()?;
        (!config.ignore_errors).then(|| Output::of(step).error_ends_run())
    }

    fn traits(&self) -> Traits {
        Traits { on_finish: true, ..Traits::default() }
    }

    fn build(&self, step: &Step, _: &BuildContext<'_>) -> Result<Arc<dyn Node>> {
        Ok(Arc::new(HttpCallNode {
            output: Output::of(step),
            config: step.parse()?,
            http: self.http.clone(),
            identity: self.identity.clone(),
        }))
    }

    fn admin_only(&self, _: &Step) -> Option<String> {
        Some(
            "http_call steps require admin permission: an http_call sends a request to a URL the definition chooses, \
             optionally with the service's own token; use a data source (reviewed once, reusable) or have an \
             administrator submit this workflow"
                .into(),
        )
    }
}

struct HttpCallNode {
    output: Output,
    config: Config,
    http: HttpClient,
    identity: Option<Arc<dyn ServiceIdentity>>,
}

#[async_trait]
impl Node for HttpCallNode {
    async fn run(&self, ctx: NodeContext) -> Outcome {
        match self.call(&ctx.state).await {
            Ok(response) => self.output.done(response),
            // An answer that is an error, or a request that was refused, ends
            // the run at once, not only its branch.
            Err(error @ (Error::Upstream(_) | Error::Forbidden(_) | Error::Invalid(_) | Error::BadRequest(_)))
                if !self.config.ignore_errors =>
            {
                Err(NodeError::Fatal(error.to_string()))
            }
            Err(error) => self.output.failed_unless(self.config.ignore_errors, &ctx, error),
        }
    }
}

impl HttpCallNode {
    async fn call(&self, state: &Object) -> Result<Value> {
        let method = self.config.method.method();
        let url = template::text(&self.config.url, state);
        let headers = self.headers(state, &url).await?;
        let mut request = self.http.request(method.clone(), &url).headers(headers).timeout(TIMEOUT);
        if self.config.method.sends_body() && carrier_expr::truthy(&self.config.body) {
            request = request.json(&template::deep(&self.config.body, state));
        }
        let response = self.http.send(request).await?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| Error::Unavailable(format!("reading the response: {}", e.without_url())))?;
        let body = mask_text(&body);
        if status >= 400 && !self.config.ignore_http_errors {
            let start: String = body.chars().take(500).collect();
            return Err(Error::Upstream(format!("HTTP {status} from {method} {}: {start}", mask_text(&url))));
        }
        Ok(json!({ "status": status, "body": body }))
    }

    /// The step's own headers win over the injected token.
    async fn headers(&self, state: &Object, url: &str) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.config.headers {
            let value = match value {
                Value::String(text) => template::text(text, state),
                other => carrier_expr::python_str(other),
            };
            let invalid = || Error::Invalid(format!("header '{name}' is not a valid HTTP header"));
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
            headers.insert(name, HeaderValue::from_str(&value).map_err(|_| invalid())?);
        }
        if self.config.auth == Auth::ServiceIdentity {
            let identity = self.identity.as_ref().ok_or_else(|| {
                Error::Invalid("auth: service_identity needs a service identity configured on this backend".into())
            })?;
            let token = identity.token(self.config.auth_identity.as_deref(), url).await?;
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| Error::Internal("the service identity token is not a valid header value".into()))?;
            value.set_sensitive(true);
            headers.entry(AUTHORIZATION).or_insert(value);
        }
        Ok(headers)
    }
}
