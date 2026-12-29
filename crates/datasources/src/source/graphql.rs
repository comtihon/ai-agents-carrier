use reqwest::{Method, RequestBuilder};

use carrier_core::{json, Error, Result, Value};
use carrier_net::mask::mask_text;
use carrier_net::HttpClient;

use super::paged::{Arguments, Protocol};
use super::Call;
use crate::template::set_path;

/// Longest part of the server's messages an error quotes.
const MAX_MESSAGE: usize = 500;

/// GraphQL over POST: a document and its variables.
pub(super) struct GraphQl;

/// The messages of `errors`; `None` when there are none.
fn messages(raw: &Value) -> Option<String> {
    let errors = raw.get("errors")?.as_array().filter(|errors| !errors.is_empty())?;
    let texts: Vec<_> =
        errors.iter().map(|e| e.get("message").and_then(Value::as_str).unwrap_or("no message")).collect();
    Some(mask_text(&texts.join("; ")).chars().take(MAX_MESSAGE).collect())
}

/// `data` without a single value: absent, null, or null in every field.
fn is_empty(data: Option<&Value>) -> bool {
    match data {
        None | Some(Value::Null) => true,
        Some(Value::Object(fields)) => fields.values().all(Value::is_null),
        Some(_) => false,
    }
}

/// Whether the result still shows `errors`: it is the whole response, or the
/// expression that cuts it asks for them.
fn shows_errors(call: &Call) -> bool {
    let given = |path: Option<&str>| path.filter(|p| !p.is_empty()).map(|p| p.contains("errors"));
    let items = call.op.paginate.as_ref().and_then(|p| p.items_path.as_deref());
    given(call.op.mapping.as_deref()).or_else(|| given(items)).unwrap_or(true)
}

impl Protocol for GraphQl {
    fn build(&self, client: &HttpClient, call: &Call, arguments: Arguments) -> Result<RequestBuilder> {
        let query = call.scope.render_text(call.op.query.as_deref().unwrap_or_default());
        let mut variables: carrier_core::Object =
            call.op.variables.iter().flatten().map(|(name, value)| (name.clone(), call.scope.render(value))).collect();
        for (path, value) in arguments.page {
            set_path(&mut variables, &path, value);
        }
        let mut request = client.request(Method::POST, &call.source.base_url);
        if let Some(credential) = arguments.credential {
            request = request.query(&[credential]);
        }
        Ok(request.json(&json!({ "query": query, "variables": Value::Object(variables) })))
    }

    fn target(&self, call: &Call) -> Result<String> {
        Ok(format!("{} {} ({})", call.op.verb(), call.source.base_url, call.op.name))
    }

    /// GraphQL reports failures with status 200. One without any data is an
    /// error, unless the result shows it; next to data it is logged.
    fn check(&self, call: &Call, raw: &Value) -> Result<()> {
        let Some(messages) = messages(raw) else { return Ok(()) };
        let (source, operation) = (&call.source.id, &call.op.name);
        if is_empty(raw.get("data")) && !shows_errors(call) {
            return Err(Error::Upstream(format!(
                "data source '{source}' operation '{operation}': GraphQL error: {messages}"
            )));
        }
        tracing::warn!(source = %source, operation = %operation, errors = %messages, "GraphQL answered with errors");
        Ok(())
    }
}
