//! Keeps credentials out of state, logs and API responses.
//!
//! Two mechanisms work together. The [`SecretMasker`] knows the *values*
//! carrier holds (environment, data source credentials, minted tokens) and
//! replaces them with `****` wherever they surface, in the encodings a script
//! would plausibly print. The shape rules recognise credentials carrier does
//! not hold and replace them with `[REDACTED]`.

mod collect;
mod shapes;
mod stream;
#[cfg(test)]
mod stream_tests;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use aho_corasick::{AhoCorasick, MatchKind};
use carrier_core::{Object, Value};
use regex::Regex;

pub use collect::{is_credential_header, is_secret_name};
pub use shapes::REDACTED;
pub use stream::MaskedStream;

/// What a known secret value is replaced with.
pub const MASK: &str = "****";

/// Query parameters whose value never belongs in a log or an error.
const SECRET_PARAMS: [&str; 12] = [
    "key",
    "api_key",
    "apikey",
    "api-key",
    "access_token",
    "token",
    "client_secret",
    "signature",
    "sig",
    "password",
    "auth",
    "secret",
];

/// The process-wide masker. Global because log output and responses are masked
/// for every component, whoever learned of the secret.
pub fn masker() -> &'static SecretMasker {
    static MASKER: LazyLock<SecretMasker> = LazyLock::new(SecretMasker::default);
    &MASKER
}

/// Replace known secret values, known credential formats and URL credentials
/// in free text.
pub fn mask_text(text: &str) -> String {
    masker().mask_text(text)
}

/// Mask secrets anywhere inside a JSON value, keys included.
pub fn mask_value(value: Value) -> Value {
    masker().mask_value(value)
}

/// Holds every known secret value.
#[derive(Default)]
pub struct SecretMasker {
    known: RwLock<Known>,
    compiled: RwLock<Arc<Compiled>>,
}

#[derive(Default)]
struct Known {
    environment: BTreeSet<String>,
    /// Database host names: no secret by shape, masked verbatim anyway.
    hosts: BTreeSet<String>,
    sources: BTreeMap<String, BTreeSet<String>>,
    /// The newest minted tokens, oldest first.
    added: Vec<String>,
    params: BTreeSet<String>,
}

/// Short-lived tokens are added every hour for as long as the process lives;
/// the oldest have long expired.
const MAX_ADDED: usize = 1000;

#[derive(Default)]
struct Compiled {
    values: Option<AhoCorasick>,
    params: Option<Regex>,
    /// For [`MaskedStream`]: the same values, to search by their beginning,
    /// the length of the longest, and a parameter that is not complete.
    needles: BTreeSet<String>,
    longest: usize,
    open_params: Option<Regex>,
}

impl Compiled {
    fn of(known: &Known) -> Self {
        let raw = known.environment.iter().chain(known.sources.values().flatten()).chain(&known.added);
        let mut needles: BTreeSet<String> = raw.flat_map(|v| collect::variants(v)).collect();
        needles.extend(known.hosts.iter().filter(|h| h.len() >= collect::MIN_LEN).cloned());
        // Longest first, so a value that contains another is masked whole.
        let values = AhoCorasick::builder().match_kind(MatchKind::LeftmostLongest).build(&needles).ok();
        let names: Vec<_> =
            SECRET_PARAMS.into_iter().chain(known.params.iter().map(String::as_str)).map(regex::escape).collect();
        let params = Regex::new(&format!(r#"(?i)((?:[?&]|%26|&amp;)(?:{})=)[^&\s'"\#<>]*"#, names.join("|"))).ok();
        let open_params =
            stream::open_params(&names.join("|"), names.iter().map(String::len).max().unwrap_or_default());
        let longest = needles.iter().map(String::len).max().unwrap_or_default();
        Self { values, params, needles, longest, open_params }
    }

    fn values<'a>(&self, text: Cow<'a, str>) -> Cow<'a, str> {
        match &self.values {
            Some(values) if text.len() >= collect::MIN_LEN && values.is_match(text.as_ref()) => {
                let masks = vec![MASK; values.patterns_len()];
                Cow::Owned(values.replace_all(&text, &masks))
            }
            _ => text,
        }
    }

    fn text(&self, text: &str) -> String {
        let text = self.values(Cow::Borrowed(text));
        let text = match (&self.params, text.contains('=')) {
            (Some(params), true) => {
                Cow::Owned(params.replace_all(&text, format!("${{1}}{REDACTED}").as_str()).into_owned())
            }
            _ => text,
        };
        shapes::redact(&text).into_owned()
    }

    fn json(&self, value: Value, text: &dyn Fn(&str) -> String, by_key: bool) -> Value {
        match value {
            Value::String(s) => Value::String(text(&s)),
            Value::Array(items) => Value::Array(items.into_iter().map(|v| self.json(v, text, by_key)).collect()),
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(k, v)| {
                        let secret = by_key && shapes::is_secret_key(&k) && is_truthy(&v);
                        let v = if secret { REDACTED.into() } else { self.json(v, text, by_key) };
                        (text(&k), v)
                    })
                    .collect::<Object>(),
            ),
            other => other,
        }
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}

impl SecretMasker {
    fn change(&self, edit: impl FnOnce(&mut Known) -> bool) {
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        if edit(&mut known) {
            let compiled = Arc::new(Compiled::of(&known));
            *self.compiled.write().unwrap_or_else(PoisonError::into_inner) = compiled;
        }
    }

    fn compiled(&self) -> Arc<Compiled> {
        let current = Arc::clone(&self.compiled.read().unwrap_or_else(PoisonError::into_inner));
        if current.params.is_some() {
            return current;
        }
        // Nothing registered yet: the fixed parameter names still apply.
        self.change(|_| true);
        Arc::clone(&self.compiled.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Learn the secrets of the process environment. Call once at startup with
    /// the same variables the settings are read from.
    pub fn load_env<'a>(&self, vars: impl IntoIterator<Item = (&'a str, &'a str)>) {
        let vars: Vec<_> = vars.into_iter().collect();
        let hosts = vars.iter().filter(|(k, _)| *k == "MONGODB_URI").flat_map(|(_, v)| collect::database_hosts(v));
        let hosts = hosts.collect();
        let environment = collect::from_env(vars);
        self.change(|known| {
            known.environment = environment;
            known.hosts = hosts;
            true
        });
    }

    /// Learn one secret obtained at run time (a minted token, a value read
    /// from Secret Manager).
    pub fn add(&self, value: &str) {
        self.change(|known| {
            if value.len() < collect::MIN_LEN || known.added.iter().any(|v| v == value) {
                return false;
            }
            if known.added.len() >= MAX_ADDED {
                known.added.remove(0);
            }
            known.added.push(value.to_owned());
            true
        });
    }

    /// Record the credentials of one data source, replacing earlier ones; an
    /// empty set forgets the source.
    pub fn set_source(&self, source_id: &str, values: impl IntoIterator<Item = String>) {
        let values: BTreeSet<String> = values.into_iter().collect();
        self.change(|known| {
            if values.is_empty() {
                return known.sources.remove(source_id).is_some();
            }
            let changed = known.sources.get(source_id) != Some(&values);
            known.sources.insert(source_id.to_owned(), values);
            changed
        });
    }

    /// Also redact the value of query parameter `name` in URLs from now on.
    pub fn add_query_param(&self, name: &str) {
        let name = name.trim().to_lowercase();
        self.change(|known| !name.is_empty() && !SECRET_PARAMS.contains(&name.as_str()) && known.params.insert(name));
    }

    /// See [`mask_text`].
    pub fn mask_text(&self, text: &str) -> String {
        self.compiled().text(text)
    }

    /// See [`mask_value`].
    pub fn mask_value(&self, value: Value) -> Value {
        let compiled = self.compiled();
        compiled.json(value, &|s| compiled.text(s), true)
    }

    /// Replace only values carrier holds, leaving look-alikes: for data that
    /// belongs to the user, such as API responses and step state.
    pub fn mask_known(&self, value: Value) -> Value {
        let compiled = self.compiled();
        compiled.json(value, &|s| compiled.values(Cow::Borrowed(s)).into_owned(), false)
    }

    /// Mask known values in a response body. With `preserve_length` each
    /// becomes as many `*`, for a stream whose length was already promised.
    /// `None` when there is nothing to mask.
    pub fn mask_bytes(&self, data: &[u8], preserve_length: bool) -> Option<Vec<u8>> {
        let compiled = self.compiled();
        let values = compiled.values.as_ref().filter(|v| v.is_match(data))?;
        let mut out = Vec::with_capacity(data.len());
        values.replace_all_with_bytes(data, &mut out, |_, found, out| {
            let width = if preserve_length { found.len() } else { MASK.len() };
            out.resize(out.len() + width, b'*');
            true
        });
        Some(out)
    }
}

/// Masks everything written through it. Wrap the log output with it: a
/// `tracing` formatter writes one whole event per call.
#[derive(Debug, Clone)]
pub struct MaskingWriter<W>(pub W);

impl<W: Write> Write for MaskingWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match std::str::from_utf8(data) {
            Ok(text) => self.0.write_all(mask_text(text).as_bytes())?,
            Err(_) => self.0.write_all(&masker().mask_bytes(data, false).unwrap_or_else(|| data.to_vec()))?,
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use carrier_core::json;

    use super::*;

    const API_KEY: &str = "unit-test-0123456789abcdef";

    fn loaded() -> SecretMasker {
        let masker = SecretMasker::default();
        masker.load_env([
            ("SOME_PROVIDER_API_KEY", API_KEY),
            ("MONGODB_URI", "mongodb+srv://app:Pw-0f-the-db%21@cluster0.ab12c.mongodb.net/carrier"),
            ("PLAIN_CONFIG", "not-a-secret-value"),
        ]);
        masker
    }

    #[test]
    fn masks_known_values_in_every_plausible_encoding() {
        let masker = loaded();
        let encoded = base64::engine::general_purpose::STANDARD.encode(API_KEY);
        for text in [API_KEY, "Pw-0f-the-db!", "Pw-0f-the-db%21", encoded.as_str(), "shard-0.ab12c.mongodb.net"] {
            let masked = masker.mask_text(&format!("<{text}>"));
            assert!(masked.contains(MASK) && !masked.contains(text), "{text}: {masked}");
        }
        assert_eq!(masker.mask_text("not-a-secret-value 12"), "not-a-secret-value 12");
    }

    #[test]
    fn masks_json_recursively() {
        let masked = loaded().mask_value(json!({
            "rows": [{"private_key": "abc", "id": 1, "n": format!("a {API_KEY} b")}],
            API_KEY: true, "access_token": "", "refresh_token": null,
        }));
        assert_eq!(
            masked,
            json!({
                "rows": [{"private_key": "[REDACTED]", "id": 1, "n": "a **** b"}],
                "****": true, "access_token": "", "refresh_token": null,
            })
        );
    }

    #[test]
    fn mask_known_leaves_look_alikes() {
        let value = json!({"access_token": "users-own", "x": API_KEY});
        assert_eq!(loaded().mask_known(value), json!({"access_token": "users-own", "x": "****"}));
    }

    #[test]
    fn follows_changes_of_runtime_secrets() {
        let masker = SecretMasker::default();
        masker.add("minted-token-1");
        masker.set_source("crm", ["crm-password-1".to_owned()]);
        assert_eq!(masker.mask_text("minted-token-1 crm-password-1"), "**** ****");
        masker.set_source("crm", ["crm-password-2".to_owned()]);
        assert_eq!(masker.mask_text("crm-password-1 crm-password-2"), "crm-password-1 ****");
        masker.set_source("crm", []);
        assert_eq!(masker.mask_text("crm-password-2"), "crm-password-2");
        masker.add("short");
        assert_eq!(masker.mask_text("a short one"), "a short one");
    }

    #[test]
    fn redacts_secret_query_parameters() {
        let masker = SecretMasker::default();
        assert_eq!(masker.mask_text("GET https://m/x?key=abc&z=1"), "GET https://m/x?key=[REDACTED]&z=1");
        assert_eq!(masker.mask_text("?appid=abc"), "?appid=abc");
        masker.add_query_param("AppId");
        assert_eq!(masker.mask_text("?appid=abc"), "?appid=[REDACTED]");
    }

    #[test]
    fn masks_bytes_with_or_without_the_length() {
        let masker = loaded();
        let body = format!("x{API_KEY}y").into_bytes();
        assert_eq!(masker.mask_bytes(&body, false).unwrap(), b"x****y");
        let kept = masker.mask_bytes(&body, true).unwrap();
        assert_eq!((kept.len(), kept[1], kept[body.len() - 1]), (body.len(), b'*', b'y'));
        assert_eq!(masker.mask_bytes(b"nothing here", false), None);
    }

    #[test]
    fn the_writer_masks_and_reports_the_original_length() {
        let mut out = Vec::new();
        let line = b"token ghp_0123456789abcdefghijklmnopqrstuvwxyz";
        assert_eq!(MaskingWriter(&mut out).write(line).unwrap(), line.len());
        assert_eq!(out, b"token [REDACTED]");
    }
}
