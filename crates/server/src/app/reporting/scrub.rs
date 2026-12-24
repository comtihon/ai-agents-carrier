//! What of an event may leave the process.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::LazyLock;

use carrier_core::{Object, Value};
use carrier_net::mask::{is_credential_header, is_secret_name, mask_text, MASK};
use regex::Regex;
use sentry::protocol::Event;

/// `api_key=…`, `"password": "…"`, `Authorization: Bearer …`, also inside a
/// string that was quoted itself. The value may have no recognisable form.
static NAMED: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let name =
        r#"[\w\-]*(?:token|secret|passw(?:or)?d|api[-_]?key|authorization|cookie|private|signature|session)[\w\-]*"#;
    let value = [
        r#""(?:[^"\\]|\\.)*""#,
        r#"\\"(?:[^"\\]|\\[^"])*\\""#,
        r"'[^']*'",
        r#"(?:(?:bearer|basic)\s+)?[^\s,;&"'(){}\[\]]+"#,
    ];
    Regex::new(&format!(r#"(?i)({name}(?:\\?["'])?\s*[:=]\s*)(?:{})"#, value.join("|"))).ok()
});

/// The fields a report may have, masked by value and by name. `None`: the event
/// could not be masked and is dropped.
pub(super) fn event(event: Event<'static>) -> Option<Event<'static>> {
    catch_unwind(AssertUnwindSafe(|| {
        Some(Event {
            event_id: event.event_id,
            timestamp: event.timestamp,
            level: event.level,
            platform: event.platform,
            sdk: event.sdk,
            release: event.release,
            environment: event.environment,
            logger: event.logger,
            message: Some(text(&event.message.unwrap_or_default())?),
            extra: match value(Value::Object(event.extra.into_iter().collect::<Object>()))? {
                Value::Object(extra) => extra.into_iter().collect(),
                _ => return None,
            },
            // Everything else, also what a later version of the library adds.
            ..Event::default()
        })
    }))
    .ok()
    .flatten()
}

fn text(raw: &str) -> Option<String> {
    // By name first: a masked value has no end the pattern could rely on.
    let named = NAMED.as_ref()?.replace_all(raw, format!("${{1}}{MASK}").as_str());
    Some(mask_text(&named))
}

fn value(raw: Value) -> Option<Value> {
    Some(match raw {
        Value::String(raw) => Value::String(text(&raw)?),
        Value::Array(items) => Value::Array(items.into_iter().map(value).collect::<Option<_>>()?),
        Value::Object(fields) => {
            let masked = fields.into_iter().map(|(name, field)| {
                let secret = is_secret_name(&name) || is_credential_header(&name);
                Some((text(&name)?, if secret { MASK.into() } else { value(field)? }))
            });
            Value::Object(masked.collect::<Option<_>>()?)
        }
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use sentry::protocol::{Breadcrumb, Exception, Request, User};

    use super::*;

    #[test]
    fn values_are_masked_by_the_name_before_them() {
        for (raw, masked) in [
            (r#"{"api_key": "short one", "n": 1}"#, r#"{"api_key": ****, "n": 1}"#),
            (r#"Body("{\"password\": \"a b\", \"n\": 1}")"#, r#"Body("{\"password\": ****, \"n\": 1}")"#),
            ("GET /x?access_token=abc&n=1", "GET /x?access_token=[REDACTED]&n=1"),
            ("authorization: Bearer abc failed", "authorization: **** failed"),
            ("Config { client_secret: 'x y', n: 1 }", "Config { client_secret: ****, n: 1 }"),
            ("step 'a': agent 'b' failed: 500", "step 'a': agent 'b' failed: 500"),
        ] {
            assert_eq!(text(raw).unwrap(), masked);
        }
    }

    #[test]
    fn an_event_keeps_only_listed_fields() {
        let secret = "short-one";
        let mut full = Event { message: Some(format!("token={secret}")), ..Event::default() };
        full.extra.insert("nested".into(), json!([{"api_key": secret, "n": 1}]));
        full.tags.insert("tag".into(), secret.into());
        full.server_name = Some(secret.into());
        full.user = Some(User { email: Some(secret.into()), ..User::default() });
        full.request = Some(Request { data: Some(secret.into()), ..Request::default() });
        full.exception.values.push(Exception { value: Some(secret.into()), ..Exception::default() });
        full.breadcrumbs.values.push(Breadcrumb { message: Some(secret.into()), ..Breadcrumb::default() });
        let sent = serde_json::to_value(event(full).unwrap()).unwrap();
        assert_eq!(
            (&sent["message"], &sent["extra"]),
            (&json!("token=****"), &json!({"nested": [{"api_key": "****", "n": 1}]}))
        );
        assert!(!sent.to_string().contains(secret), "{sent}");
        for absent in ["tags", "server_name", "user", "request", "exception", "breadcrumbs"] {
            assert_eq!(sent.get(absent), None, "{sent}");
        }
    }
}
