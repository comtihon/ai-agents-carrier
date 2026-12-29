"""Usage-limit classifier: which failures wait, until when."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone

import pytest

from app.infrastructure.orchestration.usage_limits import (
    QuotaParked,
    UsageLimit,
    UsageLimitError,
    UsageLimitPolicy,
    classify_error,
    classify_usage_limit,
    limit_error_key,
    llm_quota_key,
    quota_key,
)
from app.steps.acp_limits import classify_limit

# 2026-12-20 16:00 UTC (17:00 in Berlin).
NOW = datetime(2026, 12, 20, 16, 0, tzinfo=timezone.utc)
POLICY = UsageLimitPolicy()  # margin 120 s, retry 3600 s
MARGIN = timedelta(seconds=120)

CODEX_PM = (
    "You\u2019ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit "
    "https://chatgpt.com/settings/usage to purchase more credits or try again at 4:42 PM."
)
CODEX_AM = CODEX_PM.replace("4:42 PM", "4:52 AM")


def _classify(text: str, **kw):
    return classify_usage_limit(text, now=kw.pop("now", NOW), policy=kw.pop("policy", POLICY), **kw)


def test_codex_clock_time_today_in_utc_by_default():
    limit = _classify(CODEX_PM)
    assert limit is not None and limit.kind == "usage_limit" and limit.source == "clock"
    assert limit.resets_at == datetime(2026, 12, 20, 16, 42, tzinfo=timezone.utc)
    assert limit.resume_at == limit.resets_at + MARGIN
    assert "hit your usage limit" in limit.message and "\u2019" not in limit.message


def test_codex_am_time_already_passed_rolls_over_to_the_next_day():
    limit = _classify(CODEX_AM)
    assert limit.resets_at == datetime(2026, 12, 21, 4, 52, tzinfo=timezone.utc)


def test_clock_time_is_read_in_the_runtime_time_zone():
    # 4:42 PM in Berlin (UTC+1 in December) is 15:42 UTC: passed, so tomorrow.
    limit = _classify(CODEX_PM, tz="Europe/Berlin")
    assert limit.resets_at == datetime(2026, 12, 21, 15, 42, tzinfo=timezone.utc)
    # The policy's default zone applies when the runtime has none.
    limit = _classify(CODEX_PM, policy=UsageLimitPolicy(default_tz="America/New_York"))
    assert limit.resets_at == datetime(2026, 12, 20, 21, 42, tzinfo=timezone.utc)


def test_claude_unix_timestamp():
    ts = int(datetime(2026, 12, 20, 19, 0, tzinfo=timezone.utc).timestamp())
    limit = _classify(f"Claude AI usage limit reached|{ts}")
    assert limit.source == "unix"
    assert limit.resets_at == datetime(2026, 12, 20, 19, 0, tzinfo=timezone.utc)


def test_claude_five_hour_limit_resets_5pm():
    limit = _classify("5-hour limit reached \u2219 resets 5pm")
    assert limit.kind == "usage_limit"
    assert limit.resets_at == datetime(2026, 12, 20, 17, 0, tzinfo=timezone.utc)


def test_claude_reset_with_zone_in_parentheses():
    limit = _classify("Claude usage limit reached. Your limit resets at 3:00 PM (Europe/Berlin)")
    # 15:00 Berlin = 14:00 UTC: passed today, so tomorrow.
    assert limit.resets_at == datetime(2026, 12, 21, 14, 0, tzinfo=timezone.utc)
    limit = _classify("usage limit reached, resets 9pm (CET)")
    assert limit.resets_at == datetime(2026, 12, 20, 20, 0, tzinfo=timezone.utc)


def test_24h_clock_and_iso_and_relative_times():
    assert _classify("usage limit reached until 16:42").resets_at == datetime(2026, 12, 20, 16, 42, tzinfo=timezone.utc)
    limit = _classify("rate limit exceeded; resets at 2026-12-20T18:30:00Z")
    assert limit.source == "iso" and limit.resets_at == datetime(2026, 12, 20, 18, 30, tzinfo=timezone.utc)
    limit = _classify("You've reached your usage limit. Try again in 2 hours 30 minutes.")
    assert limit.source == "relative" and limit.resets_at == NOW + timedelta(hours=2, minutes=30)


def test_http_429_with_retry_after():
    limit = _classify("HTTP 429 Too Many Requests from llm-proxy (Retry-After: 120)")
    assert limit.kind == "rate_limited" and limit.source == "retry_after"
    assert limit.resume_at == NOW + timedelta(seconds=120) + MARGIN


def test_unknown_reset_is_tried_again_after_the_retry_interval():
    first = _classify("Error: quota exceeded for this model")
    assert first.source == "retry" and first.resets_at is None
    assert first.resume_at == NOW + timedelta(seconds=3600)
    policy = UsageLimitPolicy(retry_s=600)
    assert _classify("rate limit hit", policy=policy).resume_at == NOW + timedelta(seconds=600)


@pytest.mark.parametrize("text", [
    "You're out of usage credits",
    "Your org is out of usage",
    "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.",
    "Error code: 429 - {'error': {'message': 'You exceeded your current quota, please check your plan and billing details.', 'type': 'insufficient_quota'}}",
    "HTTP 402 Payment Required",
])
def test_an_account_out_of_credits_is_a_limit_without_a_reset(text):
    limit = _classify(text)
    assert limit is not None and limit.kind == "credits_exhausted"
    assert limit.resets_at is None and limit.source == "retry"
    assert limit.resume_at == NOW + timedelta(seconds=POLICY.retry_s)


@pytest.mark.parametrize("text", [
    "pod crashed",
    "connection reset by peer",
    "line 429: unexpected token",
    "line 402: unexpected token",
    "",
])
def test_other_errors_are_not_limits(text):
    assert _classify(text) is None


def test_classify_error_prefers_a_classified_usage_limit_error():
    limit = UsageLimit(kind="usage_limit", message="spent", resets_at=None, resume_at=NOW, source="reset")
    exc = UsageLimitError(limit, key="llm:openai")
    assert classify_error(exc) is limit and limit_error_key(exc) == "llm:openai"
    wrapped = RuntimeError("step failed")
    wrapped.__cause__ = exc
    assert classify_error(wrapped) is limit and limit_error_key(wrapped) == "llm:openai"
    text_only = RuntimeError(CODEX_PM)
    assert classify_error(text_only, now=NOW, policy=POLICY).kind == "usage_limit"
    assert limit_error_key(text_only) is None and classify_error(RuntimeError("boom")) is None


def test_quota_keys():
    class Agent:
        id = "coder"
        default_runtime = "runner"
        runner_id = "gmk"
        acp_agent = "codex"

    assert quota_key(Agent(), "coder") == "runner:gmk:codex"
    Agent.default_runtime = "k8s"
    assert quota_key(Agent(), "coder") == "agent:coder"
    assert llm_quota_key("openai") == "llm:openai" and llm_quota_key(None) == "llm:default"
    assert "runtime 'agent:coder'" in str(QuotaParked("agent:coder", "fix", "spent"))


def test_acp_classifier_recognises_codex_text_without_structured_data():
    info = classify_limit(f"Internal error: {CODEX_PM}", None, now=NOW)
    assert info is not None and info.kind == "usage_limit"
    assert info.resets_at == datetime(2026, 12, 20, 16, 42, tzinfo=timezone.utc)
    info = classify_limit("HTTP 429 Too Many Requests", None, now=NOW)
    assert info is not None and info.kind == "rate_limited"
    assert classify_limit("Internal error: something broke", None, now=NOW) is None
