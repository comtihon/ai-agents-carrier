//! Usage limits as the ACP adapters report them.
//!
//! claude-agent-acp sends `usage_update._meta["_claude/rateLimit"]` during a
//! turn and fails the prompt with the CLI's text and `data.errorKind`;
//! codex-acp fails it with `data.codex_error_info`. How much is left: [`super::meters`].

use std::sync::LazyLock;

use carrier_core::Value;
use chrono::{DateTime, Utc};
use regex::Regex;

use super::{limit_kind, reset_time, LimitKind, LimitPolicy, ResetSource, UsageLimit};
use crate::text::{clip, pattern, plain_punctuation};

const CLAUDE_RESETTING: [&str; 2] = ["You've hit your", "You've reached your"];
const CLAUDE_EXHAUSTED: [&str; 7] = [
    "You're out of usage credits",
    "Your org is out of usage",
    "Your seat type doesn't include",
    "Your usage allocation has been disabled",
    "Your group's usage limit is set to $0",
    "requires usage credits",
    "You're out of extra usage",
];
static CODEX_EXHAUSTED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"out of credits|spend cap|Quota exceeded|not included in your plan|Upgrade to Plus to continue")
});
static LEGACY_UNIX: LazyLock<Regex> = LazyLock::new(|| pattern(r"usage limit reached\|\d{10}"));
static INTERNAL_ERROR: LazyLock<Regex> = LazyLock::new(|| pattern(r"^Internal error:?\s*"));

/// What a failed prompt says about the provider's quota.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptLimit {
    /// Nothing more until the reset (or the retry interval, or new credits).
    Spent { kind: LimitKind, resets_at: Option<DateTime<Utc>>, message: String },
    /// A 429 or an overload the adapter did not absorb: worth a retry in the
    /// same session.
    Transient { message: String },
}

impl PromptLimit {
    pub fn message(&self) -> &str {
        match self {
            Self::Spent { message, .. } | Self::Transient { message } => message,
        }
    }

    /// The limit that ends the step; a transient one that did not go away
    /// counts as a usage limit without a reset time.
    pub fn into_usage_limit(self, now: DateTime<Utc>, policy: &LimitPolicy) -> UsageLimit {
        match self {
            Self::Spent { kind, resets_at, message } => {
                UsageLimit::new(kind, &message, resets_at.map(|at| (at, ResetSource::Unknown)), now, policy)
            }
            Self::Transient { message } => UsageLimit::new(LimitKind::UsageLimit, &message, None, now, policy),
        }
    }
}

fn reported_reset(rate_limit: Option<&Value>) -> Option<DateTime<Utc>> {
    let meta = rate_limit.filter(|m| m["status"] == "rejected")?;
    ["resetsAt", "overageResetsAt"]
        .iter()
        .filter_map(|k| meta[*k].as_f64())
        .find(|v| *v > 0.0)
        .and_then(|v| DateTime::from_timestamp(v as i64, 0))
}

fn error_text(message: &str, data: &Value) -> String {
    let fields = ["message", "details", "detail"].iter().filter_map(|k| data[*k].as_str());
    let parts = std::iter::once(message).chain(fields).chain(data.as_str());
    plain_punctuation(parts.filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ").trim())
}

/// The limit a failed `session/prompt` reports; `None` for any other error.
/// `rate_limit` is the last `_claude/rateLimit` of the turn, `tz` the agent
/// machine's time zone (Codex prints local times).
pub fn classify_prompt_error(
    message: &str,
    data: &Value,
    rate_limit: Option<&Value>,
    tz: Option<&str>,
    now: DateTime<Utc>,
) -> Option<PromptLimit> {
    let text = error_text(message, data);
    let message = clip(&INTERNAL_ERROR.replace(&text, ""), 500).to_owned();
    let from_text = || reset_time(&text, now, tz).map(|(at, _)| at);
    let codex = &data["codex_error_info"];
    // Newer adapters send an object keyed by the error name.
    let codex = codex.as_str().or_else(|| codex.as_object().and_then(|o| o.keys().next()).map(String::as_str));
    match codex {
        Some("usage_limit_exceeded") => {
            let resets_at = from_text();
            let kind = if resets_at.is_none() && CODEX_EXHAUSTED.is_match(&text) {
                LimitKind::CreditsExhausted
            } else {
                LimitKind::UsageLimit
            };
            return Some(PromptLimit::Spent { kind, resets_at, message });
        }
        Some("server_overloaded") => return Some(PromptLimit::Transient { message }),
        _ => {}
    }
    let error_kind = data["errorKind"].as_str().unwrap_or_default();
    if CLAUDE_EXHAUSTED.iter().any(|p| text.contains(p)) || matches!(error_kind, "billing_error" | "account_on_hold") {
        return Some(PromptLimit::Spent { kind: LimitKind::CreditsExhausted, resets_at: None, message });
    }
    let reported = reported_reset(rate_limit);
    if CLAUDE_RESETTING.iter().any(|p| text.contains(p)) || LEGACY_UNIX.is_match(&text) {
        let resets_at = reported.or_else(from_text);
        return Some(PromptLimit::Spent { kind: LimitKind::UsageLimit, resets_at, message });
    }
    match error_kind {
        "rate_limit" if rate_limit.is_some_and(|m| m["status"] == "rejected") => {
            return Some(PromptLimit::Spent { kind: LimitKind::UsageLimit, resets_at: reported, message });
        }
        "rate_limit" | "overloaded" => return Some(PromptLimit::Transient { message }),
        _ => {}
    }
    Some(match limit_kind(&text)? {
        LimitKind::RateLimited => PromptLimit::Transient { message },
        LimitKind::CreditsExhausted => {
            PromptLimit::Spent { kind: LimitKind::CreditsExhausted, resets_at: None, message }
        }
        LimitKind::UsageLimit => PromptLimit::Spent { kind: LimitKind::UsageLimit, resets_at: from_text(), message },
    })
}

#[cfg(test)]
mod tests {
    use carrier_core::json;
    use chrono::TimeZone;

    use super::*;

    fn at(d: u32, h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, d, h, m, 0).unwrap()
    }

    fn read(message: &str, data: Value, tz: Option<&str>) -> Option<PromptLimit> {
        classify_prompt_error(message, &data, None, tz, at(26, 12, 0))
    }

    #[test]
    fn spent_limits_and_their_reset() {
        use LimitKind::*;
        let codex = |m: &str| json!({"message": m, "codex_error_info": "usage_limit_exceeded"});
        let cases = [
            ("Internal error: You've hit your limit · resets 3pm (Europe/Berlin)", json!({"errorKind": "rate_limit"}), None, UsageLimit, Some(at(26, 14, 0))),
            ("Internal error: You've hit your session limit · resets 9:30am", json!({}), Some("UTC"), UsageLimit, Some(at(27, 9, 30))),
            ("Internal error: You've hit your weekly limit · resets Oct 30, 9am (UTC)", json!({}), None, UsageLimit, Some(at(30, 9, 0))),
            ("Internal error: You're out of usage credits", json!({}), None, CreditsExhausted, None),
            ("Internal error: x", json!({"errorKind": "billing_error"}), None, CreditsExhausted, None),
            ("Internal error", codex("You've hit your usage limit. Try again at 3:42 PM."), Some("America/New_York"), UsageLimit, Some(at(26, 19, 42))),
            ("Internal error", codex("You've hit your usage limit. Visit https://x to purchase more credits or try again at Oct 28th, 2026 1:05 AM."), Some("UTC"), UsageLimit, Some(at(28, 1, 5))),
            ("Internal error", codex("You've hit your usage limit. Try again later."), None, UsageLimit, None),
            ("Internal error", codex("You hit your spend cap set in your workspace. Increase your spend cap to continue."), None, CreditsExhausted, None),
            ("Internal error", json!({"codex_error_info": {"usage_limit_exceeded": {}}}), None, UsageLimit, None),
        ];
        for (message, data, tz, kind, resets_at) in cases {
            match read(message, data.clone(), tz) {
                Some(PromptLimit::Spent { kind: k, resets_at: r, message: m }) => {
                    assert_eq!((k, r), (kind, resets_at), "{message} {data}");
                    assert!(!m.starts_with("Internal error:"));
                }
                other => panic!("{message}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_reported_reset_wins_over_the_text() {
        let meta = json!({"status": "rejected", "resetsAt": 1_793_100_000, "rateLimitType": "five_hour"});
        let limit = classify_prompt_error(
            "Internal error: You've hit your limit · resets 3pm",
            &json!({"errorKind": "rate_limit"}),
            Some(&meta),
            None,
            at(26, 12, 0),
        );
        let Some(PromptLimit::Spent { resets_at, .. }) = limit else { panic!("{limit:?}") };
        assert_eq!(resets_at, DateTime::from_timestamp(1_793_100_000, 0));
    }

    #[test]
    fn transient_and_other_errors() {
        for (message, data) in [
            ("Internal error", json!({"codex_error_info": "server_overloaded"})),
            ("HTTP 429 Too Many Requests", Value::Null),
            ("x", json!({"errorKind": "rate_limit"})),
        ] {
            assert!(matches!(read(message, data, None), Some(PromptLimit::Transient { .. })), "{message}");
        }
        assert_eq!(read("Internal error: model stream dropped", json!({}), None), None);
        assert_eq!(read("agent exited before answering session/prompt", json!({"code": 1}), None), None);
    }
}
