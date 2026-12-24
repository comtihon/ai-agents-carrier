//! What an agent says about its own work: the `STEP_STATUS` protocol.

use std::sync::LazyLock;

use carrier_core::{Object, Value};
use regex::{Regex, RegexBuilder};

use crate::text::pattern;

const REPLY_PROTOCOL: &str = "\n\n## Step result\n\n\
Finish your reply with one line saying whether you did what the task asked:\n\
`STEP_STATUS: ok`, or `STEP_STATUS: failed: <one-line reason>` when you could not \
(a tool or MCP server you needed was unavailable, access was denied, a check you were \
asked to pass did not pass). Never report ok for work you did not do.\n\
When what stops you is something only a person can fix (a permission or credential \
you lack, such as a token without a scope the change needs, or a decision that is \
not yours), report `STEP_STATUS: needs_human: <what the person must do>` \
instead: a retry would fail the same way. Leave your finished work in place and say \
where it is (pushed commits, a patch file).";

const STRUCTURED_PROTOCOL: &str =
    "\n\nAlso include `step_status`: `\"ok\"`, or `\"failed\"` together with `step_error` \
(one line) when you could not do what the task asked. Never report ok for work you did \
not do. When only a person can fix what stops you (a permission or credential you lack, \
a decision that is not yours), use `\"needs_human\"` instead of `\"failed\"`, with \
`step_error` saying what the person must do: a retry would fail the same way.";

/// The instruction appended to the system prompt of every agent step.
pub fn result_protocol(structured: bool) -> &'static str {
    if structured {
        STRUCTURED_PROTOCOL
    } else {
        REPLY_PROTOCOL
    }
}

static MARKER: LazyLock<Regex> = LazyLock::new(|| {
    let source = r"^[ \t>*_`]*STEP_STATUS[ \t*_`]*:[ \t*_`]*(?P<status>[A-Za-z_-]+)[ \t*_`]*(?:[:\-–—][ \t]*(?P<reason>.*?))?[ \t*_`]*\r?$";
    RegexBuilder::new(source)
        .case_insensitive(true)
        .multi_line(true)
        .build()
        .unwrap_or_else(|_| pattern("STEP_STATUS:"))
});

/// `text` without its status lines, so JSON or YAML in it still parses.
pub fn strip_status_lines(text: &str) -> String {
    MARKER.replace_all(text, "").trim().to_owned()
}

/// What the agent reported about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// Nothing, or a word outside the protocol.
    Silent,
    Ok,
    Failed(Option<String>),
    /// Only a person can fix it: a retry cannot help.
    NeedsHuman(Option<String>),
}

impl Report {
    fn new(status: &str, reason: Option<String>) -> Self {
        match status.trim().to_lowercase().as_str() {
            "ok" | "success" | "succeeded" | "done" | "completed" | "pass" | "passed" => Self::Ok,
            "failed" | "failure" | "fail" | "error" => Self::Failed(reason),
            "needs_human" | "needs-human" | "blocked" => Self::NeedsHuman(reason),
            _ => Self::Silent,
        }
    }
}

/// The agent's report, removed from `result` of its output. A structured
/// `step_status` wins over a marker line; of several lines the last counts.
pub fn extract_report(output: &mut Object) -> Report {
    let mut status = None;
    let mut reason = None;
    if let Some(Value::String(text)) = output.get_mut("result") {
        if let Some(last) = MARKER.captures_iter(text).last() {
            status = last.name("status").map(|m| m.as_str().to_owned());
            reason = last.name("reason").map(|m| m.as_str().trim().to_owned()).filter(|r| !r.is_empty());
        }
        if status.is_some() {
            *text = strip_status_lines(text);
        }
    }
    if let Some(word) = output.get("step_status").and_then(Value::as_str).filter(|w| !w.trim().is_empty()) {
        status = Some(word.to_owned());
        let named =
            ["step_error", "step_reason"].iter().filter_map(|k| output.get(*k)).find(|v| carrier_expr::truthy(v));
        reason = named.map(|v| carrier_expr::python_str(v).trim().to_owned()).or(reason);
    }
    status.map_or(Report::Silent, |s| Report::new(&s, reason))
}

#[cfg(test)]
mod tests {
    use carrier_core::json;

    use super::*;

    fn read(output: Value) -> (Report, Value) {
        let Value::Object(mut output) = output else { panic!("object expected") };
        let report = extract_report(&mut output);
        (report, output.get("result").cloned().unwrap_or(Value::Null))
    }

    #[test]
    fn marker_lines() {
        let failed = |r: &str| Report::Failed(Some(r.into()));
        for (text, report, rest) in [
            ("All good.\nSTEP_STATUS: ok", Report::Ok, "All good."),
            ("x\n**STEP_STATUS: failed: no access**", failed("no access"), "x"),
            ("> `STEP_STATUS: failed - tests red`\ny", failed("tests red"), "y"),
            ("STEP_STATUS: failed: a\nSTEP_STATUS: ok", Report::Ok, ""),
            ("step_status: needs_human: grant the scope", Report::NeedsHuman(Some("grant the scope".into())), ""),
            ("STEP_STATUS: failed", Report::Failed(None), ""),
            ("nothing here", Report::Silent, "nothing here"),
            ("the STEP_STATUS: ok line goes last", Report::Silent, "the STEP_STATUS: ok line goes last"),
        ] {
            assert_eq!(read(json!({"result": text})), (report, json!(rest)), "{text}");
        }
    }

    #[test]
    fn a_structured_status_wins() {
        let output = json!({"result": "STEP_STATUS: ok", "step_status": "Failed", "step_error": "no token"});
        assert_eq!(read(output).0, Report::Failed(Some("no token".into())));
    }
}
