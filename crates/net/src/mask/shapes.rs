//! Recognises credentials by what they look like, for those carrier does not
//! hold itself: what an API answered, or a user pasted.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

pub const REDACTED: &str = "[REDACTED]";

/// JSON keys whose value is a credential whatever it looks like.
pub(super) const SECRET_KEYS: [&str; 8] = [
    "access_token",
    "id_token",
    "refresh_token",
    "private_key",
    "client_secret",
    "private_key_id",
    "secret_access_key",
    "aws_secret_access_key",
];

// The word boundaries keep `sk-…` from matching inside `task-<uuid>`, and
// `1//…` inside base64. The other prefixes are distinct enough to be found
// right behind a letter too, as in `token%3Dghp_…`.
const SHAPES: &str = concat!(
    r"ya29\.[0-9A-Za-z_\-.]{20,}",          // Google access token
    r"|\b1//[0-9A-Za-z_\-]{30,}",           // Google refresh token
    r"|sk-ant-[0-9A-Za-z_\-]{20,}",         // Anthropic
    r"|sk-or-v1-[0-9A-Fa-f]{32,}",          // OpenRouter
    r"|\bsk-(?:proj-)?[0-9A-Za-z_\-]{32,}", // OpenAI style
    r"|AIza[0-9A-Za-z_\-]{35}",             // Google API key
    r"|gh[pousr]_[0-9A-Za-z]{36,}",         // GitHub
    r"|github_pat_[0-9A-Za-z_]{40,}",
    r"|xox[abposr]-[0-9A-Za-z\-]{10,}", // Slack
    r"|pat-(?:na|eu)1-[0-9a-f\-]{30,}", // HubSpot private app
    r"|AKIA[0-9A-Z]{16}",               // AWS access key id
    r"|(?s:-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----)",
);

// The patterns are literals, exercised by the tests below; `None` cannot happen
// there and would only disable one of them.
pub(super) static SHAPE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(SHAPES).ok());
pub(super) static JSON_FIELD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(&format!(r#"(?i)("(?:{})"\s*:\s*")(?:[^"\\]|\\.)+""#, SECRET_KEYS.join("|"))).ok());
pub(super) static URL_PASSWORD: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?i)\b([a-z][a-z0-9+.\-]*://[^/\s:@"']+:)[^/\s@"']+@"#).ok());

fn replace<'a>(text: Cow<'a, str>, pattern: &LazyLock<Option<Regex>>, with: &str) -> Cow<'a, str> {
    let Some(pattern) = pattern.as_ref() else { return text };
    match pattern.replace_all(&text, with) {
        Cow::Borrowed(_) => text,
        Cow::Owned(changed) => Cow::Owned(changed),
    }
}

pub(super) fn redact(text: &str) -> Cow<'_, str> {
    let text = replace(Cow::Borrowed(text), &JSON_FIELD, r#"${1}[REDACTED]""#);
    let text = replace(text, &URL_PASSWORD, "${1}[REDACTED]@");
    replace(text, &SHAPE, REDACTED)
}

/// Whether a JSON object's `key` holds a credential.
pub(super) fn is_secret_key(key: &str) -> bool {
    SECRET_KEYS.iter().any(|k| k.eq_ignore_ascii_case(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials_but_keeps_data() {
        for secret in [
            "ya29.c.b0AXv0zTPabcdefghijklmnopqrstuvwxyz",
            "1//0abcdefghijklmnopqrstuvwxyz012345",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123",
            "sk-or-v1-0123456789abcdef0123456789abcdef",
            "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789",
            "AIzaSyA0123456789abcdefghijklmnopqrstuv",
            "ghp_0123456789abcdefghijklmnopqrstuvwxyz",
            "github_pat_0123456789abcdefghijklmnopqrstuvwxyz0123",
            "xoxb-1234567890-abcdef",
            concat!("pat-", "na1-01234567-89ab-cdef-0123-456789abcdef"),
            "AKIAIOSFODNN7EXAMPLE",
            "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----",
        ] {
            assert_eq!(redact(&format!("key {secret} here")), "key [REDACTED] here", "{secret}");
        }
        // Glued to a word: URL-encoded, or part of a longer name.
        for (glued, expected) in [
            ("next%3Dghp_0123456789abcdefghijklmnopqrstuvwxyz", "next%3D[REDACTED]"),
            ("x_AKIAIOSFODNN7EXAMPLE", "x_[REDACTED]"),
            ("a1ya29.c.b0AXv0zTPabcdefghijklmnopqrstuvwxyz", "a1[REDACTED]"),
            ("key%3Dsk-ant-api03-abcdefghijklmnopqrstuvwxyz0123", "key%3D[REDACTED]"),
        ] {
            assert_eq!(redact(glued), expected);
        }
        for data in ["task-0123456789abcdef0123456789abcdef0123", "https://api.example/v1/x", "148471", "a@b.c"] {
            assert_eq!(redact(data), data);
        }
    }

    #[test]
    fn redacts_json_fields_and_url_passwords() {
        assert_eq!(
            redact(r#"{"access_token": "a\"b", "expires_in": 3599, "ID_TOKEN":"x"}"#),
            r#"{"access_token": "[REDACTED]", "expires_in": 3599, "ID_TOKEN":"[REDACTED]"}"#
        );
        assert_eq!(redact("see postgres://bob:hunter2@db/x"), "see postgres://bob:[REDACTED]@db/x");
    }
}
