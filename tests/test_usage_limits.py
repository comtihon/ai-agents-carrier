"""Usage-limit classifier: which failures wait, until when."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone

import pytest

from app.infrastructure.orchestration.usage_limits import (
    UsageLimitPolicy,
    classify_usage_limit,
    over_limit_reason,
    too_long,
)
from app.steps.acp_limits import classify_limit

# 2026-12-20 16:00 UTC (17:00 in Berlin).
NOW = datetime(2026, 12, 20, 16, 0, tzinfo=timezone.utc)
POLICY = UsageLimitPolicy()  # margin 120 s, backoff 900 s, max 26 h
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


def test_unknown_reset_backs_off_doubling_and_capped():
    first = _classify("Error: quota exceeded for this model")
    assert first.source == "backoff" and first.resets_at is None
    assert first.resume_at == NOW + timedelta(seconds=900)
    assert _classify("rate limit hit", backoff_attempt=1).resume_at == NOW + timedelta(seconds=1800)
    assert _classify("rate limit hit", backoff_attempt=10).resume_at == NOW + timedelta(seconds=POLICY.backoff_max_s)


@pytest.mark.parametrize("text", [
    "pod crashed",
    "connection reset by peer",
    "line 429: unexpected token",
    "You're out of usage credits",
    "Your org is out of usage",
    "",
])
def test_other_errors_and_exhausted_quota_do_not_wait(text):
    assert _classify(text) is None


def test_a_wait_past_the_max_fails_with_a_clear_reason():
    policy = UsageLimitPolicy(max_wait_s=600)
    limit = _classify(CODEX_PM, policy=policy)
    assert too_long(limit, NOW, policy, NOW)
    assert "USAGE_LIMIT_MAX_WAIT_SECONDS" in over_limit_reason(limit, policy)
    # Counted from when the limit was first hit, not from now.
    assert not too_long(limit, NOW, POLICY, NOW)
    assert too_long(limit, NOW - timedelta(hours=26), POLICY, NOW)


def test_acp_classifier_recognises_codex_text_without_structured_data():
    info = classify_limit(f"Internal error: {CODEX_PM}", None, now=NOW)
    assert info is not None and info.kind == "usage_limit"
    assert info.resets_at == datetime(2026, 12, 20, 16, 42, tzinfo=timezone.utc)
    info = classify_limit("HTTP 429 Too Many Requests", None, now=NOW)
    assert info is not None and info.kind == "rate_limited"
    assert classify_limit("Internal error: something broke", None, now=NOW) is None
