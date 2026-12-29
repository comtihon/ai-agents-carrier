//! Recognises an agent or LLM that is out of quota, and when to try it again.
//!
//! [`classify`] reads plain text, whatever the runtime. [`acp`] reads the
//! structured signals of the ACP adapters first and falls back to the text.

pub mod acp;
pub mod meters;
mod reset;

use std::sync::LazyLock;

use carrier_core::model::{AgentDefinition, RuntimeKind};
use carrier_core::Error;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

pub use reset::{reset_time, ResetSource};

use crate::text::{clip, one_line, pattern, plain_punctuation};

/// Prepended to the prompt of a step that runs again after a usage limit.
pub const RESUME_NOTE: &str = "Resumed after a usage limit of your runtime; continue where you left off. \
    Check the branch/PR state first: an earlier attempt may already have pushed work.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    /// A plan's window is used up.
    #[default]
    UsageLimit,
    RateLimited,
    /// Ends when the owner adds credits, not by itself.
    CreditsExhausted,
}

/// When a limited runtime is tried again.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct LimitPolicy {
    /// Clock times without a zone are read in it when the runtime has none.
    pub default_tz: String,
    /// Added to the reset time the runtime gave.
    pub margin_s: u64,
    /// Used when no reset time is known.
    pub retry_s: u64,
}

impl Default for LimitPolicy {
    fn default() -> Self {
        Self { default_tz: "UTC".into(), margin_s: 120, retry_s: 3600 }
    }
}

/// A runtime out of quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageLimit {
    #[serde(default)]
    pub kind: LimitKind,
    /// The runtime's own words, shortened.
    #[serde(default)]
    pub message: String,
    /// `None` when the runtime did not say.
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    /// The reset plus the margin, or now plus the retry interval.
    pub resume_at: DateTime<Utc>,
    pub source: ResetSource,
}

impl UsageLimit {
    pub fn new(
        kind: LimitKind,
        message: &str,
        reset: Option<(DateTime<Utc>, ResetSource)>,
        now: DateTime<Utc>,
        policy: &LimitPolicy,
    ) -> Self {
        let seconds = |s: u64| TimeDelta::seconds(i64::try_from(s).unwrap_or(i64::from(u32::MAX)));
        let (resets_at, resume_at, source) = match reset {
            Some((at, source)) => (Some(at), at.max(now) + seconds(policy.margin_s), source),
            None => (None, now + seconds(policy.retry_s), ResetSource::Retry),
        };
        Self {
            kind,
            message: clip(&one_line(&plain_punctuation(message)), 500).to_owned(),
            resets_at,
            resume_at,
            source,
        }
    }

    /// The limit as an error a runtime returns. The text carries the reset
    /// time in a form [`Self::of_error`] reads back exactly.
    pub fn into_error(self) -> Error {
        let reset = self.resets_at.map(|at| format!(" (resets at {})", at.to_rfc3339_opts(SecondsFormat::Secs, true)));
        Error::Exhausted(format!("{}{}", self.message, reset.unwrap_or_default()))
    }

    /// The limit an error reports. [`Error::Exhausted`] always is one; any
    /// other error only when its text says so.
    pub fn of_error(error: &Error, tz: Option<&str>, now: DateTime<Utc>, policy: &LimitPolicy) -> Option<Self> {
        let text = error.to_string();
        classify(&text, tz, now, policy).or_else(|| {
            matches!(error, Error::Exhausted(_)).then(|| {
                let reset = reset_time(&text, now, tz.or(Some(&policy.default_tz)));
                Self::new(LimitKind::UsageLimit, &text, reset, now, policy)
            })
        })
    }
}

static EXHAUSTED: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"out of (?:usage )?credits|out of extra usage|org is out of usage|spend cap|seat type doesn't include|usage allocation has been disabled|usage limit is set to \$0|requires usage credits|not included in your plan|billing (?:hard )?limit|insufficient[_ ]quota|account (?:is )?on hold|credit balance is too low|insufficient (?:credits|balance|funds)|payment required|(?:http|status|code|error)\D{0,12}\b402\b|exceeded your current quota|run out of (?:tokens|credits)",
    )
});
static USAGE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"hit your (?:usage )?limit|reached your (?:usage )?limit|you've hit your|you've reached your|usage limit|(?:\d+-hour|weekly|daily|session|opus|sonnet) limit reached|limit reached|usage_limit_exceeded|plan limit",
    )
});
static RATE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"rate[ _-]?limit|too many requests|quota exceeded|exceeded (?:your |the )?(?:current )?quota|resource[_ ]exhausted|(?:http|status|code|error)\D{0,12}\b429\b|\b429\b\s*(?:too many|rate)",
    )
});
static HAS_RESET: LazyLock<Regex> = LazyLock::new(|| pattern(r"try again at|resets?\b"));

/// The kind of limit `text` reports; `None` when it reports something else.
pub fn limit_kind(text: &str) -> Option<LimitKind> {
    let text = plain_punctuation(text);
    if EXHAUSTED.is_match(&text) && !HAS_RESET.is_match(&text) {
        Some(LimitKind::CreditsExhausted)
    } else if USAGE.is_match(&text) {
        Some(LimitKind::UsageLimit)
    } else if RATE.is_match(&text) {
        Some(LimitKind::RateLimited)
    } else {
        None
    }
}

/// The usage limit an error text reports. `tz` is the runtime's time zone.
pub fn classify(text: &str, tz: Option<&str>, now: DateTime<Utc>, policy: &LimitPolicy) -> Option<UsageLimit> {
    let kind = limit_kind(text)?;
    let reset = match kind {
        LimitKind::CreditsExhausted => None,
        _ => reset_time(text, now, tz.or(Some(&policy.default_tz))),
    };
    Some(UsageLimit::new(kind, text, reset, now, policy))
}

/// Whose quota an agent uses: its runner's agent, its pool, else its own.
pub fn quota_key(agent: &AgentDefinition) -> String {
    match (agent.default_runtime, &agent.runner_id, &agent.pool_id) {
        (RuntimeKind::Runner, Some(runner), _) => {
            format!("runner:{runner}:{}", agent.acp_agent.as_deref().unwrap_or_default())
        }
        (RuntimeKind::Pool, _, Some(pool)) => format!("pool:{pool}"),
        _ => format!("agent:{}", agent.id),
    }
}

/// The quota key of an LLM provider's account.
pub fn llm_quota_key(provider: Option<&str>) -> String {
    format!("llm:{}", provider.unwrap_or("default"))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::testing::agent;

    const CODEX_PM: &str = "You\u{2019}ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 4:42 PM.";

    fn at(d: u32, h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap()
    }

    /// 2026-12-20 16:00 UTC, 17:00 in Berlin.
    fn now() -> DateTime<Utc> {
        at(20, 16, 0)
    }

    fn read(text: &str, tz: Option<&str>) -> UsageLimit {
        classify(text, tz, now(), &LimitPolicy::default()).unwrap()
    }

    #[test]
    fn reset_times() {
        let unix = format!("Claude AI usage limit reached|{}", at(20, 19, 0).timestamp());
        let am = CODEX_PM.replace("4:42 PM", "4:52 AM");
        use ResetSource::*;
        let cases: &[(&str, Option<&str>, DateTime<Utc>, ResetSource)] = &[
            (CODEX_PM, None, at(20, 16, 42), Clock),
            (&am, None, at(21, 4, 52), Clock),
            (CODEX_PM, Some("Europe/Berlin"), at(21, 15, 42), Clock),
            (&unix, None, at(20, 19, 0), Unix),
            ("5-hour limit reached \u{2219} resets 5pm", None, at(20, 17, 0), Clock),
            ("Claude usage limit reached. Your limit resets at 3:00 PM (Europe/Berlin)", None, at(21, 14, 0), Clock),
            ("usage limit reached, resets 9pm (CET)", None, at(20, 20, 0), Clock),
            ("usage limit reached until 16:42", None, at(20, 16, 42), Clock),
            ("rate limit exceeded; resets at 2026-12-20T18:30:00Z", None, at(20, 18, 30), Iso),
            ("You've reached your usage limit. Try again in 2 hours 30 minutes.", None, at(20, 18, 30), Relative),
            ("HTTP 429 Too Many Requests from llm-proxy (Retry-After: 120)", None, at(20, 16, 2), RetryAfter),
        ];
        for (text, tz, reset, source) in cases {
            let limit = read(text, *tz);
            assert_eq!((limit.resets_at, limit.source), (Some(*reset), *source), "{text}");
            assert_eq!(limit.resume_at, *reset + TimeDelta::seconds(120));
        }
        assert!(read(CODEX_PM, None).message.contains("You've hit your usage limit"));
        let policy = LimitPolicy { default_tz: "America/New_York".into(), ..LimitPolicy::default() };
        assert_eq!(classify(CODEX_PM, None, now(), &policy).unwrap().resets_at, Some(at(20, 21, 42)));
    }

    #[test]
    fn unknown_reset_is_tried_again_after_the_retry_interval() {
        let limit = read("Error: quota exceeded for this model", None);
        assert_eq!((limit.resets_at, limit.source), (None, ResetSource::Retry));
        assert_eq!(limit.resume_at, now() + TimeDelta::seconds(3600));
    }

    #[test]
    fn an_account_out_of_credits_has_no_reset() {
        for text in [
            "You're out of usage credits",
            "Your org is out of usage",
            "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.",
            "Error code: 429 - {'error': {'message': 'You exceeded your current quota, please check your plan and billing details.', 'type': 'insufficient_quota'}}",
            "HTTP 402 Payment Required",
        ] {
            let limit = read(text, None);
            assert_eq!((limit.kind, limit.resets_at), (LimitKind::CreditsExhausted, None), "{text}");
        }
    }

    #[test]
    fn other_errors_are_not_limits() {
        for text in
            ["pod crashed", "connection reset by peer", "line 429: unexpected token", "line 402: unexpected token", ""]
        {
            assert_eq!(classify(text, None, now(), &LimitPolicy::default()), None, "{text}");
        }
    }

    #[test]
    fn a_limit_survives_the_trip_through_an_error() {
        let policy = LimitPolicy::default();
        for text in ["You've hit your limit · resets 3pm (Europe/Berlin)", "You're out of usage credits", "spent"] {
            let reset = reset_time(text, now(), None);
            let limit = UsageLimit::new(LimitKind::UsageLimit, text, reset, now(), &policy);
            let back = UsageLimit::of_error(&limit.clone().into_error(), None, now(), &policy).unwrap();
            assert_eq!((back.resets_at, back.resume_at), (limit.resets_at, limit.resume_at));
        }
        assert_eq!(UsageLimit::of_error(&Error::Internal("boom".into()), None, now(), &policy), None);
    }

    #[test]
    fn quota_keys() {
        let mut a = agent("coder");
        assert_eq!(quota_key(&a), "agent:coder");
        a.default_runtime = RuntimeKind::Runner;
        a.runner_id = Some("gmk".into());
        a.acp_agent = Some("codex".into());
        assert_eq!(quota_key(&a), "runner:gmk:codex");
        a.default_runtime = RuntimeKind::Pool;
        a.pool_id = Some("team".into());
        assert_eq!(quota_key(&a), "pool:team");
        assert_eq!(
            (llm_quota_key(Some("openai")).as_str(), llm_quota_key(None).as_str()),
            ("llm:openai", "llm:default")
        );
    }
}
