use reqwest::{Method, RequestBuilder};

use carrier_core::{json, Result, Value};
use carrier_net::HttpClient;

use super::paged::{Arguments, Protocol};
use super::Call;
use crate::template::set_path;

/// GraphQL over POST: a document and its variables.
pub(super) struct GraphQl;

impl Protocol for GraphQl {
    fn build(&self, client: &HttpClient, call: &Call, arguments: Arguments) -> Result<RequestBuilder> {
        let query = call.scope.render_text(call.op.query.as_deref().unwrap_or_default());
        let mut variables: carrier_core::Object = call.op.variables.iter().flatten()
            .map(|(name, value)| (name.clone(), call.scope.render(value)))
            .collect();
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
}
