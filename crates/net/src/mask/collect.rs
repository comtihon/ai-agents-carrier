//! Finds the secret values among names and settings.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use carrier_core::Value;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use regex::Regex;

/// Shorter values are ignored: masking `true` or a port number would mangle
/// ordinary data and protect nothing.
pub(super) const MIN_LEN: usize = 8;

// Matched at the end, so `SERVICE_AUTH_TOKEN_URL` is configuration while
// `MCP_JIRA_API_TOKEN` is a secret.
static SECRET_NAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:^|[_\-])(?:KEY|APIKEY|TOKEN|SECRET|PASSWORD|PASSWD|PASS|PRIVATE_KEY|CREDENTIAL|CREDENTIALS|AUTH_HEADER|DSN|MONGODB_URI|DATABASE_URL)$",
    )
    .ok()
});

/// Values that are configuration even under a secret-looking name: flags,
/// numbers, names of environment variables, references, hosts, plain URLs.
static NOT_SECRET: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:true|false|none|null|\d+(?:\.\d+)?|[A-Z]{1,15}|[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+|\$\{?[A-Za-z_][A-Za-z0-9_]*\}?|(?:[a-z0-9\-]+\.)+[a-z]{2,}(?::\d+)?|https?://[^\s@]+)$",
    )
    .ok()
});

static URL_WITH_PASSWORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?i)[a-z][a-z0-9+.\-]*://[^/\s:@]+:[^/\s@]+@[^\s"']+"#).ok());

static CREDENTIAL_HEADER: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)authorization|api[-_]?key|token|secret|password|passwd|private|signature|cookie|session").ok()
});

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|p| p.is_match(text))
}

/// A name that denotes a secret (`*_TOKEN`, `*_KEY`, `password`, ...).
pub fn is_secret_name(name: &str) -> bool {
    matches(&SECRET_NAME, name.trim())
}

/// A header or query parameter whose value is a credential.
pub fn is_credential_header(name: &str) -> bool {
    matches(&CREDENTIAL_HEADER, name)
}

struct Uri<'a> {
    scheme: &'a str,
    authority: &'a str,
    user: &'a str,
    password: &'a str,
    hosts: &'a str,
}

/// Splits by hand: a MongoDB URI lists several hosts, which `Url` refuses.
fn split_uri(uri: &str) -> Option<Uri<'_>> {
    let (scheme, rest) = uri.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (userinfo, hosts) = authority.rsplit_once('@')?;
    let (user, password) = userinfo.split_once(':')?;
    (!password.is_empty()).then_some(Uri { scheme, authority, user, password, hosts })
}

fn decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

/// The forms in which drivers and errors echo a URI's credential.
fn uri_parts(uri: &str, found: &mut BTreeSet<String>) {
    let Some(parts) = split_uri(uri) else { return };
    let (user, password) = (decode(parts.user), decode(parts.password));
    found.extend([
        uri.trim().to_owned(),
        parts.password.to_owned(),
        password.clone(),
        format!("{}:{}", parts.user, parts.password),
        format!("{user}:{password}"),
        parts.authority.to_owned(),
        format!("{}://{}", parts.scheme, parts.authority),
    ]);
}

/// Host names of a database URI with a password. Driver errors quote the
/// members an SRV name resolved to, so the cluster's own domain counts too.
pub(super) fn database_hosts(uri: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let Some(parts) = split_uri(uri) else { return found };
    for host in parts.hosts.split(',') {
        let name = host.rsplit_once(':').map_or(host, |(name, _)| name).trim().to_lowercase();
        if name.is_empty() || name == "localhost" || name == "127.0.0.1" {
            continue;
        }
        if let Some((_, domain)) = name.split_once('.').filter(|(_, domain)| domain.matches('.').count() >= 2) {
            found.insert(domain.to_owned());
        }
        found.insert(name);
    }
    found
}

fn urls_with_password(text: &str, found: &mut BTreeSet<String>) {
    if let Some(pattern) = URL_WITH_PASSWORD.as_ref() {
        pattern.find_iter(text).for_each(|m| uri_parts(m.as_str(), found));
    }
}

/// Secrets in a (nested) JSON value: by key name, plus URLs with a password.
fn walk(value: &Value, key: &str, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => map.iter().for_each(|(k, v)| walk(v, k, found)),
        Value::Array(items) => items.iter().for_each(|v| walk(v, key, found)),
        Value::String(text) => {
            if is_secret_name(key) {
                found.insert(text.clone());
            }
            urls_with_password(text, found);
        }
        _ => {}
    }
}

/// The secret values in an environment. `SECRET_ENV_NAMES` names further
/// variables that hold one.
pub(super) fn from_env<'a>(vars: impl IntoIterator<Item = (&'a str, &'a str)>) -> BTreeSet<String> {
    let vars: Vec<_> = vars.into_iter().filter(|(_, v)| !v.is_empty()).collect();
    let extra: BTreeSet<&str> = vars
        .iter()
        .filter(|(name, _)| *name == "SECRET_ENV_NAMES")
        .flat_map(|(_, v)| v.split(',').map(str::trim))
        .collect();
    let mut found = BTreeSet::new();
    for (name, value) in vars {
        if name == "MONGODB_URI" {
            uri_parts(value, &mut found);
            continue;
        }
        if is_secret_name(name) || extra.contains(name) {
            found.insert(value.to_owned());
        }
        if value.trim_start().starts_with(['{', '[']) {
            if let Ok(json) = serde_json::from_str(value) {
                walk(&json, "", &mut found);
                continue;
            }
        }
        urls_with_password(value, &mut found);
    }
    found
}

/// The forms of `value` a script would plausibly print: as is, URL-encoded,
/// JSON-escaped, base64, and each long line of a PEM block on its own.
pub(super) fn variants(value: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let raw = value.trim();
    if raw.len() < MIN_LEN || matches(&NOT_SECRET, raw) {
        return out;
    }
    let mut candidates = BTreeSet::from([raw.to_owned()]);
    // PEM keys travel through the environment with a literal "\n".
    if raw.contains("\\n") {
        candidates.insert(raw.replace("\\n", "\n"));
    }
    for candidate in candidates.clone() {
        let lines = candidate.lines().map(str::trim).filter(|l| l.len() >= 16 && !l.starts_with("-----"));
        candidates.extend(lines.map(str::to_owned));
    }
    // What most URL encoders leave alone.
    const UNRESERVED: &percent_encoding::AsciiSet =
        &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    // `encodeURIComponent` leaves these alone too.
    const COMPONENT: &percent_encoding::AsciiSet =
        &UNRESERVED.remove(b'!').remove(b'\'').remove(b'(').remove(b')').remove(b'*');
    for candidate in candidates {
        out.insert(utf8_percent_encode(&candidate, COMPONENT).to_string());
        let encoded = utf8_percent_encode(&candidate, UNRESERVED).to_string();
        out.insert(encoded.replace("%20", "+"));
        out.insert(encoded);
        if let Ok(json) = serde_json::to_string(&candidate) {
            let json = &json[1..json.len() - 1];
            out.insert(json.to_owned());
            // Python escapes everything that is not ASCII.
            let mut units = [0; 2];
            let ascii = json.chars().map(|c| match c {
                c if c.is_ascii() => c.to_string(),
                c => c.encode_utf16(&mut units).iter().map(|unit| format!("\\u{unit:04x}")).collect(),
            });
            out.insert(ascii.collect());
        }
        for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
            out.insert(engine.encode(&candidate));
        }
        out.insert(candidate);
    }
    out.retain(|v| v.len() >= MIN_LEN);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_secret_names_from_configuration() {
        for name in ["MCP_JIRA_API_TOKEN", "SLACK_SIGNING_SECRET", "MONGODB_URI", "password", "api_key", "SENTRY_DSN"] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["SERVICE_AUTH_TOKEN_URL", "AGENT_FORWARDED_CONFIG_KEYS", "monkey", "BASE_URL", ""] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn skips_values_that_are_configuration() {
        for value in ["true", "12345678", "SOME_ENV_NAME", "${SOME_REF}", "api.example.com:443", "https://x.example/y"]
        {
            assert!(variants(value).is_empty(), "{value}");
        }
        assert!(!variants("ABCDEFGH12345678").is_empty());
    }

    #[test]
    fn knows_the_encodings_of_javascript_and_python() {
        let found = variants("pass!word(\u{fc})&x");
        // encodeURIComponent, then json.dumps.
        assert!(found.contains("pass!word(%C3%BC)%26x") && found.contains(r"pass!word(\u00fc)&x"), "{found:?}");
    }

    #[test]
    fn finds_the_credentials_of_a_database_uri() {
        let uri = "mongodb+srv://app:p%21word%23x@cluster0.ab12c.mongodb.net/db?retryWrites=true";
        let found = from_env([("MONGODB_URI", uri)]);
        for part in ["p!word#x", "p%21word%23x", "app:p!word#x", "app:p%21word%23x@cluster0.ab12c.mongodb.net"] {
            assert!(found.contains(part), "{part}: {found:?}");
        }
        let hosts = database_hosts(uri);
        assert!(hosts.contains("cluster0.ab12c.mongodb.net") && hosts.contains("ab12c.mongodb.net"));
        assert!(database_hosts("mongodb://localhost:27017").is_empty());
        let several = database_hosts("mongodb://u:p@a.internal:1,b.internal:2/x");
        assert_eq!(several.into_iter().collect::<Vec<_>>(), ["a.internal", "b.internal"]);
    }

    #[test]
    fn finds_secrets_nested_in_json_settings() {
        let found = from_env([
            ("GBRAIN_TEAMS", r#"{"t1": {"url": "https://b", "api_key": "team-brain-key"}}"#),
            ("SECRET_ENV_NAMES", "ODD_ONE"),
            ("ODD_ONE", "odd-secret-value"),
            ("PLAIN", "not-a-secret-value"),
            ("PROXY", "http://bob:hunter22@proxy:1"),
        ]);
        assert!(found.contains("team-brain-key") && found.contains("odd-secret-value") && found.contains("hunter22"));
        assert!(!found.contains("not-a-secret-value"));
    }
}
