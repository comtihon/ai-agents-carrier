"""Recognise an agent attempt that failed on its runtime's usage limit, and when to try again.

Subscription runtimes (Codex on a ChatGPT plan, Claude Code on a Claude plan)
stop working when the plan's window is used up and say so in plain text:

    You’ve hit your usage limit. Upgrade to Pro (…) or try again at 4:42 PM.
    Claude AI usage limit reached|1766246400
    5-hour limit reached ∙ resets 5pm
    usage limit reached … resets at 3:00 PM (Europe/Berlin)
    HTTP 429 Too Many Requests … Retry-After: 120

An account out of credits (an API key's balance, a spend cap) is a limit too:
it has no reset time, it ends when the owner adds credits.

Such a failure is not the agent's fault. ``classify_usage_limit`` turns the
text into a ``UsageLimit`` with the time to try again (``resume_at``); what
happens then is the workflow's ``fail_on_quota`` choice
(``app.application.quota_queue``): fail the run, or park it in the runtime's
queue until the limit is over.

The ACP executor reads the adapter's structured signal
(``app.steps.acp_limits``) and raises ``UsageLimitError``; this module is the
text-level net under it, for every runtime and every message that signal does
not cover.

Times without a date are the next occurrence after *now* in the runtime's time
zone (the runner's, else ``USAGE_LIMIT_DEFAULT_TZ``). A margin
(``USAGE_LIMIT_RESUME_MARGIN_SECONDS``) is added to the reset. When no reset
time can be read (credits, a limit that does not say), the runtime is tried
again every ``QUOTA_RETRY_SECONDS``.
"""

from __future__ import annotations

import asyncio
import logging
import re
from collections.abc import Awaitable, Callable
from contextvars import ContextVar
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone, tzinfo
from email.utils import parsedate_to_datetime
from typing import Any, Literal
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

UsageLimitKind = Literal["usage_limit", "rate_limited", "credits_exhausted"]

logger = logging.getLogger(__name__)

# Set by the step around its agent call: tells the quota queue the runtime
# answered (it has quota), before the step is over. Called when the agent stops
# to wait for a human, so a probe run that waits for an answer does not keep
# the other runs on its runtime waiting too.
runtime_answered: ContextVar[Callable[[], Awaitable[None]] | None] = ContextVar("runtime_answered", default=None)


def once(fn: Callable[[], Awaitable[None]]) -> Callable[[], Awaitable[None]]:
    """*fn*, run at most once."""
    done = False

    async def call() -> None:
        nonlocal done
        if not done:
            done = True
            await fn()

    return call


async def notify_runtime_answered() -> None:
    hook = runtime_answered.get()
    if hook is None:
        return
    try:
        await hook()
    except Exception:
        logger.warning("telling the quota queue the runtime answered failed", exc_info=True)

RESUME_NOTE = (
    "Resumed after a usage limit of your runtime; continue where you left off. Check the branch/PR "
    "state first: an earlier attempt may already have pushed work."
)


# ─── policy and clock ────────────────────────────────────────────────────────


@dataclass(frozen=True)
class UsageLimitPolicy:
    """When to try a limited runtime again (``USAGE_LIMIT_*``, ``QUOTA_RETRY_SECONDS``)."""

    default_tz: str = "UTC"
    margin_s: float = 120.0
    # No reset time known: try again after this long.
    retry_s: float = 3600.0

    @classmethod
    def from_settings(cls, settings: Any = None) -> "UsageLimitPolicy":
        if settings is None:
            from app.core.config import get_settings

            settings = get_settings()
        return cls(
            default_tz=str(getattr(settings, "usage_limit_default_tz", "UTC") or "UTC"),
            margin_s=float(getattr(settings, "usage_limit_resume_margin_seconds", 120)),
            retry_s=float(getattr(settings, "quota_retry_seconds", 3600)),
        )


class Clock:
    """Wall clock and sleep; tests swap in a fake through ``set_clock``."""

    def now(self) -> datetime:
        return datetime.now(timezone.utc)

    async def sleep(self, seconds: float) -> None:
        await asyncio.sleep(seconds)


_clock: Clock = Clock()


def clock() -> Clock:
    return _clock


def set_clock(new: Clock | None) -> None:
    """Replace the clock (None: the wall clock again)."""
    global _clock
    _clock = new or Clock()


# ─── the result ──────────────────────────────────────────────────────────────


@dataclass
class UsageLimit:
    kind: UsageLimitKind
    # The runtime's own words (shortened).
    message: str
    # When the runtime said the limit resets; None when it did not say.
    resets_at: datetime | None
    # When to try again: the reset plus the margin, or now + the retry interval.
    resume_at: datetime
    # How resume_at was found: unix | retry_after | iso | relative | clock | retry
    source: str
    extra: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "kind": self.kind,
            "message": self.message,
            "resets_at": self.resets_at.isoformat() if self.resets_at else None,
            "resume_at": self.resume_at.isoformat(),
            "source": self.source,
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "UsageLimit":
        return cls(
            kind=data.get("kind") or "usage_limit",
            message=str(data.get("message") or ""),
            resets_at=parse_iso(data.get("resets_at")),
            resume_at=parse_iso(data.get("resume_at")) or clock().now(),
            source=str(data.get("source") or "unknown"),
        )


# ─── detection ───────────────────────────────────────────────────────────────

# The account is out of credits (or capped): no reset, it ends when the owner
# adds credits. Waited for like any limit, tried again every retry interval.
_EXHAUSTED = re.compile(
    r"out of (?:usage )?credits|out of extra usage|org is out of usage|spend cap|seat type doesn't include"
    r"|usage allocation has been disabled|usage limit is set to \$0|requires usage credits"
    r"|not included in your plan|billing (?:hard )?limit|insufficient[_ ]quota|account (?:is )?on hold"
    r"|credit balance is too low|insufficient (?:credits|balance|funds)|payment required"
    r"|(?:http|status|code|error)\D{0,12}\b402\b"
    r"|exceeded your current quota|run out of (?:tokens|credits)",
    re.I,
)
_USAGE = re.compile(
    r"hit your (?:usage )?limit|reached your (?:usage )?limit|you've hit your|you've reached your"
    r"|usage limit|(?:\d+-hour|weekly|daily|session|opus|sonnet) limit reached|limit reached"
    r"|usage_limit_exceeded|plan limit",
    re.I,
)
_RATE = re.compile(
    r"rate[ _-]?limit|too many requests|quota exceeded|exceeded (?:your |the )?(?:current )?quota"
    r"|resource[_ ]exhausted|(?:http|status|code|error)\D{0,12}\b429\b|\b429\b\s*(?:too many|rate)",
    re.I,
)

_UNIX = re.compile(r"(?:\||resets?_?at\W{0,4}|reset\W{0,4})(\d{10})(?!\d)", re.I)
# A bare number of seconds (the header); "retry after 2 hours" is relative, "after 4:42" a clock time.
_RETRY_AFTER = re.compile(r"retry[-_ ]after\W{0,4}(\d+(?:\.\d+)?)(?![\d.])(?!\s*(?:[ap]\.?m\b|:|[a-z]))", re.I)
_RETRY_AFTER_DATE = re.compile(r"retry[-_ ]after\W{0,4}([A-Z][a-z]{2}, \d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT)")
_ISO = re.compile(
    r"(?:reset|try again|retry|until|after|available)[^0-9]{0,40}"
    r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)",
    re.I,
)
_UNIT = r"(?P<n>\d+(?:\.\d+)?)\s*(?P<u>seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d)\b"
_RELATIVE = re.compile(
    r"(?:try again|retry|resets?|available(?: again)?|wait)\s+(?:in|after)\s+"
    r"((?:(?:\d+(?:\.\d+)?)\s*(?:seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d)\b(?:\s*(?:,|and)?\s*)?)+)",
    re.I,
)
_CLOCK = re.compile(
    r"(?:try again at|resets?(?:\s+at)?|available(?:\s+again)?\s+at|until)\s+"
    r"(?:(?P<mon>[A-Za-z]{3})[a-z]*\.?\s+(?P<day>\d{1,2})(?:st|nd|rd|th)?,?\s*(?:(?P<year>\d{4})\s*)?(?:,?\s*at\s+)?)?"
    r"(?P<h>\d{1,2})(?::(?P<m>\d{2}))?\s*(?P<ampm>[ap]\.?m\.?)?(?![\d:])"
    r"(?:\s*\((?P<tz>[^)]{1,40})\)|\s+(?P<tz2>[A-Z]{2,5}|UTC[+-]\d{1,2})\b)?",
    re.I,
)

_MONTHS = {m: i for i, m in enumerate(("jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"), 1)}
_UNIT_S = {"s": 1, "m": 60, "h": 3600, "d": 86400}
# Abbreviations ZoneInfo does not know, as fixed offsets (hours).
_ABBR = {
    "UTC": 0, "GMT": 0, "Z": 0, "WET": 0, "WEST": 1, "BST": 1, "CET": 1, "CEST": 2, "EET": 2, "EEST": 3,
    "MSK": 3, "IST": 5.5, "JST": 9, "KST": 9, "AEST": 10, "AEDT": 11,
    "EST": -5, "EDT": -4, "CST": -6, "CDT": -5, "MST": -7, "MDT": -6, "PST": -8, "PDT": -7,
}


def _normalise(text: str) -> str:
    return (
        text.replace("\u2019", "'").replace("\u2018", "'").replace("\u202f", " ").replace("\u00a0", " ")
    )


def parse_iso(value: Any) -> datetime | None:
    if isinstance(value, datetime):
        return value if value.tzinfo else value.replace(tzinfo=timezone.utc)
    if not value:
        return None
    try:
        parsed = datetime.fromisoformat(str(value).replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)


def zone(name: str | None) -> tzinfo | None:
    """A time zone from an IANA name, an abbreviation or ``UTC+2``; None when unknown."""
    if not name:
        return None
    name = name.strip()
    upper = name.upper()
    if upper in _ABBR:
        return timezone(timedelta(hours=_ABBR[upper]))
    m = re.fullmatch(r"(?:UTC|GMT)\s*([+-]\d{1,2})(?::?(\d{2}))?", upper)
    if m:
        hours = int(m.group(1))
        minutes = int(m.group(2) or 0) * (1 if hours >= 0 else -1)
        return timezone(timedelta(hours=hours, minutes=minutes))
    try:
        return ZoneInfo(name)
    except (ZoneInfoNotFoundError, ValueError):
        return None


def _clock_time(m: re.Match[str], tz: tzinfo, now: datetime) -> datetime | None:
    hour = int(m.group("h"))
    minute = int(m.group("m") or 0)
    ampm = (m.group("ampm") or "").lower().replace(".", "")
    if ampm:
        if not 1 <= hour <= 12:
            return None
        hour = hour % 12 + (12 if ampm == "pm" else 0)
    elif m.group("m") is None:
        return None  # a bare number ("resets 5") is not a time
    if hour > 23 or minute > 59:
        return None
    local_now = now.astimezone(tz)
    mon = (m.group("mon") or "").lower()[:3]
    try:
        if mon in _MONTHS:
            year = int(m.group("year") or local_now.year)
            at = datetime(year, _MONTHS[mon], int(m.group("day")), hour, minute, tzinfo=tz)
            if not m.group("year") and at < local_now - timedelta(days=1):
                at = at.replace(year=year + 1)
        else:
            at = datetime(local_now.year, local_now.month, local_now.day, hour, minute, tzinfo=tz)
            # The next occurrence: a time that passed (more than a minute ago) is tomorrow's.
            if at <= local_now - timedelta(minutes=1):
                at = datetime.combine(at.date() + timedelta(days=1), at.timetz())
    except ValueError:
        return None
    return at.astimezone(timezone.utc)


def _relative(span: str) -> float:
    total = 0.0
    for m in re.finditer(_UNIT, span, re.I):
        total += float(m.group("n")) * _UNIT_S[m.group("u")[0].lower()]
    return total


def reset_time(text: str, *, now: datetime, tz: str | None = None) -> tuple[datetime | None, str]:
    """When *text* says the limit resets, and how that was read ("" when it does not say)."""
    text = _normalise(text)
    m = _UNIX.search(text)
    if m:
        return datetime.fromtimestamp(int(m.group(1)), timezone.utc), "unix"
    m = _RETRY_AFTER.search(text)
    if m:
        return now + timedelta(seconds=float(m.group(1))), "retry_after"
    m = _RETRY_AFTER_DATE.search(text)
    if m:
        try:
            return parsedate_to_datetime(m.group(1)).astimezone(timezone.utc), "retry_after"
        except (TypeError, ValueError):
            pass
    m = _ISO.search(text)
    if m:
        at = parse_iso(m.group(1).replace(" ", "T", 1))
        if at is not None:
            return at, "iso"
    m = _RELATIVE.search(text)
    if m:
        seconds = _relative(m.group(1))
        if seconds > 0:
            return now + timedelta(seconds=seconds), "relative"
    for m in _CLOCK.finditer(text):
        named = zone(m.group("tz") or m.group("tz2"))
        local = named or zone(tz) or timezone.utc
        at = _clock_time(m, local, now)
        if at is not None:
            return at, "clock"
    return None, ""


def is_usage_limit(text: str) -> UsageLimitKind | None:
    """The kind of limit *text* reports, or None (not a limit)."""
    if not text:
        return None
    text = _normalise(text)
    usage = _USAGE.search(text)
    has_reset = bool(re.search(r"try again at|resets?\b", text, re.I))
    if _EXHAUSTED.search(text) and not has_reset:
        return "credits_exhausted"
    if usage:
        return "usage_limit"
    if _RATE.search(text):
        return "rate_limited"
    return None


def classify_usage_limit(
    error_text: str | None,
    *,
    now: datetime | None = None,
    tz: str | None = None,
    policy: UsageLimitPolicy | None = None,
) -> UsageLimit | None:
    """The usage limit *error_text* reports, with when to try again; None for any other error.

    *tz* is the runtime's time zone (clock times without a zone are read in
    it; default ``policy.default_tz``). Without a reset time the runtime is
    tried again after ``policy.retry_s``.
    """
    if not error_text:
        return None
    kind = is_usage_limit(error_text)
    if kind is None:
        return None
    policy = policy or UsageLimitPolicy()
    now = now or clock().now()
    resets_at, source = reset_time(error_text, now=now, tz=tz or policy.default_tz) if kind != "credits_exhausted" else (None, "")
    if resets_at is not None:
        resume_at = max(resets_at, now) + timedelta(seconds=policy.margin_s)
    else:
        resume_at, source = now + timedelta(seconds=policy.retry_s), "retry"
    message = re.sub(r"\s+", " ", _normalise(error_text)).strip()
    return UsageLimit(kind=kind, message=message[:500], resets_at=resets_at, resume_at=resume_at, source=source)


class UsageLimitError(RuntimeError):
    """An agent or LLM call failed on its runtime's usage limit, already classified.

    Raised where the limit is read from a structured signal (the ACP adapter)
    or where the runtime is known (*key*, e.g. the meta-LLM's ``llm:<provider>``)
    so the caller need not guess either from the text.
    """

    def __init__(self, limit: UsageLimit, key: str | None = None) -> None:
        super().__init__(limit.message or limit.kind)
        self.limit = limit
        self.key = key


class QuotaParked(Exception):
    """The run waits for a runtime's quota: stop executing it, keep it resumable.

    Raised out of a node; ``stream_graph_to_pause`` catches it and sets the run
    ``waiting_quota`` without failing it. LangGraph runs the node again from
    the last checkpoint when the run is resumed (``app.application.quota_queue``).
    """

    def __init__(self, key: str, step_id: str, message: str) -> None:
        super().__init__(f"[step '{step_id}'] waiting for runtime '{key}': {message}")
        self.key = key
        self.step_id = step_id
        self.message = message


def classify_error(
    exc: BaseException, *, now: datetime | None = None, tz: str | None = None, policy: UsageLimitPolicy | None = None,
) -> UsageLimit | None:
    """The usage limit an exception reports (``UsageLimitError`` or its text); None for any other error."""
    found = _find_limit_error(exc)
    if found is not None:
        return found.limit
    return classify_usage_limit(limit_text(exc), now=now, tz=tz, policy=policy)


def limit_error_key(exc: BaseException) -> str | None:
    """The runtime key a ``UsageLimitError`` (or its cause) names, if any."""
    found = _find_limit_error(exc)
    return found.key if found is not None else None


def _find_limit_error(exc: BaseException | None) -> UsageLimitError | None:
    seen = 0
    while exc is not None and seen < 8:
        if isinstance(exc, UsageLimitError):
            return exc
        exc = exc.__cause__ or exc.__context__
        seen += 1
    return None


def limit_text(exc: BaseException | None = None, *parts: Any) -> str:
    """Everything an agent failure says, as one text to classify."""
    texts: list[str] = []
    if exc is not None:
        texts.append(str(exc))
        reason = getattr(exc, "reason", None)
        if isinstance(reason, str):
            texts.append(reason)
        mapped = getattr(exc, "mapped_result", None)
        if isinstance(mapped, dict):
            texts += [v for v in mapped.values() if isinstance(v, str)]
    for p in parts:
        if isinstance(p, str):
            texts.append(p)
        elif isinstance(p, dict):
            texts += [v for v in p.values() if isinstance(v, str)]
    return "\n".join(t for t in texts if t)


# ─── the runtime an agent runs on ────────────────────────────────────────────


@dataclass
class RuntimeInfo:
    # Agents sharing a key share a quota (one runner's agent, one pool).
    key: str | None = None
    tz: str | None = None
    runner_id: str | None = None
    runner_agent: str | None = None


def quota_key(agent_def: Any, agent_id: str | None) -> str:
    """The lock key of an agent's quota: its runner's agent, its pool, else the agent itself."""
    return runtime_key(agent_def) or f"agent:{agent_id or getattr(agent_def, 'id', None) or 'unknown'}"


def llm_quota_key(provider: str | None) -> str:
    """The lock key of the meta-LLM's account."""
    return f"llm:{provider or 'default'}"


def runtime_key(agent_def: Any) -> str | None:
    """What an agent's quota belongs to: its runner's agent, or its pool."""
    kind = getattr(agent_def, "default_runtime", None)
    if kind == "runner" and getattr(agent_def, "runner_id", None):
        return f"runner:{agent_def.runner_id}:{getattr(agent_def, 'acp_agent', None) or ''}"
    if kind == "pool" and getattr(agent_def, "pool_id", None):
        return f"pool:{agent_def.pool_id}"
    return None


async def runtime_info(agent_def: Any) -> RuntimeInfo:
    """Quota key and time zone of *agent_def* (as the step runs it). Never raises."""
    info = RuntimeInfo(key=runtime_key(agent_def))
    agent_input = getattr(agent_def, "agent_input", None) or {}
    tz = agent_input.get("timezone") or agent_input.get("tz") if isinstance(agent_input, dict) else None
    info.tz = str(tz) if tz else None
    if getattr(agent_def, "default_runtime", None) == "runner" and getattr(agent_def, "runner_id", None):
        try:
            from app.application.runners import get_runner_hub

            hub = get_runner_hub()
            runner = await hub.backend.get_runner(agent_def.runner_id) if hub.backend is not None else None
        except Exception:
            runner = None
        if runner is not None:
            info.runner_id = runner.id
            info.runner_agent = getattr(agent_def, "acp_agent", None) or getattr(runner, "default_agent", None)
            info.tz = info.tz or getattr(runner, "tz", None)
    return info


async def mark_runner_limited(info: RuntimeInfo, limit: UsageLimit) -> None:
    """Tell the runner hub the agent is out of quota, so other steps wait before launching it."""
    if not info.runner_id or not info.runner_agent:
        return
    try:
        from app.application.runners import get_runner_hub
        from app.domain.models.runner import AgentLimit

        await get_runner_hub().set_limit(
            info.runner_id, info.runner_agent,
            AgentLimit(until=limit.resets_at or limit.resume_at, kind="usage_limit", message=limit.message, updated_at=clock().now()),
        )
    except Exception:  # best effort: the queue does not depend on it
        logger.debug("recording the runner's usage limit failed", exc_info=True)


# ─── the run's pause ─────────────────────────────────────────────────────────


async def save_pause(run: Any, repo: Any, pause: Any) -> None:
    """Set (or with None clear) ``run.pause`` and persist just that field.

    *pause* is a ``RunPause`` or None. Ownership errors propagate (the run
    changed hands: stop); anything else is logged.
    """
    from app.domain.exceptions import RunOwnershipLostError, StaleRunWriteError

    if run is None:
        return
    if pause is None and getattr(run, "pause", None) is None:
        return
    run.pause = pause
    if repo is None:
        return
    try:
        set_pause = getattr(repo, "set_pause", None)
        if set_pause is not None:
            data = pause.model_dump(mode="python") if pause is not None else None
            await set_pause(run.id, data, epoch=getattr(run, "epoch", None))
        else:
            await repo.update(run)
    except (RunOwnershipLostError, StaleRunWriteError):
        raise
    except Exception:
        logger.exception("run %s: failed to persist the usage-limit pause", run.id)
