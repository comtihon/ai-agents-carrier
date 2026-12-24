use std::collections::BTreeMap;

use reqwest::{Method, RequestBuilder};

use carrier_core::{Error, Object, Result, Value};
use carrier_expr::python_str;
use carrier_net::HttpClient;

use super::paged::{Arguments, Protocol};
use super::Call;
use crate::model::PageLocation;
use crate::template::{references, set_path};

/// Sent unless a source sets its own; some APIs refuse requests without one.
pub(crate) fn user_agent() -> &'static str {
    concat!("carrier/", env!("CARGO_PKG_VERSION"))
}

/// REST: path, query string and JSON body.
pub(super) struct Http;

fn url(call: &Call) -> Result<String> {
    let path = call.scope.render_path(&call.op)?;
    let base = call.source.base_url.trim_end_matches('/');
    Ok(if path.is_empty() { base.to_owned() } else { format!("{base}/{}", path.trim_start_matches('/')) })
}

/// Query arguments as sent: a list repeats its name.
fn pairs(arguments: &BTreeMap<String, Value>) -> Vec<(&str, String)> {
    let text = |value: &Value| match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        other => python_str(other),
    };
    let mut pairs = Vec::new();
    for (name, value) in arguments {
        match value {
            Value::Array(items) => pairs.extend(items.iter().map(|item| (name.as_str(), text(item)))),
            value => pairs.push((name.as_str(), text(value))),
        }
    }
    pairs
}

impl Protocol for Http {
    fn build(&self, client: &HttpClient, call: &Call, arguments: Arguments) -> Result<RequestBuilder> {
        let op = &call.op;
        let verb = op.verb();
        let method = Method::from_bytes(verb.as_bytes())
            .map_err(|_| Error::Invalid(format!("Operation '{}': '{verb}' is not an HTTP method", op.name)))?;

        let mut query: BTreeMap<String, Value> = BTreeMap::new();
        for (name, template) in op.query_params.iter().flatten() {
            let value = call.scope.render_text(template);
            if !value.is_null() && value != "" {
                query.insert(name.clone(), value);
            }
        }

        // Parameters no template mentions go where the verb carries its input.
        let mentioned = references(op);
        let loose = op.params.iter().filter(|p| !mentioned.iter().any(|r| r.uses_param(&p.name)));
        let loose = loose.filter_map(|p| Some((p.name.clone(), call.scope.param(&p.name)?.clone())));
        let mut body = Object::new();
        if op.reads_by_verb() {
            query.extend(loose);
        } else {
            body.extend(loose);
        }

        let place = op.paginate.as_ref().map(|p| call.source.page_location(op, p));
        for (path, value) in arguments.page {
            if place == Some(PageLocation::Query) {
                query.insert(path, value);
            } else {
                set_path(&mut body, &path, value);
            }
        }
        // Last, so no parameter of the same name can replace the credential.
        if let Some((name, secret)) = arguments.credential {
            query.insert(name, Value::String(secret));
        }

        let mut request = client.request(method, &url(call)?);
        if !query.is_empty() {
            request = request.query(&pairs(&query));
        }
        if !body.is_empty() {
            request = request.json(&body);
        }
        Ok(request)
    }

    fn target(&self, call: &Call) -> Result<String> {
        Ok(format!("{} {}", call.op.verb(), url(call)?))
    }
}
