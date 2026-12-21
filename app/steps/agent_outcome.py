"""Deterministic outcome of an agent step: did the agent do what was asked?

The meta-LLM quality gate is optional (``use_meta_llm: false``, or no
provider configured, in which case it passes everything). Without it an agent
step used to finish whatever the agent achieved: a turn the agent refused,
an empty answer, or prose saying "I couldn't do any of this" all ended as
``finished``. The rules here decide without an LLM, before the meta-LLM runs:

1. The ACP turn ended on ``refusal``, ``max_tokens`` or ``max_turn_requests``.
2. The agent reported failure itself: ``step_status: failed`` in its
   structured output, or a ``STEP_STATUS: failed: <reason>`` line in its
   reply (``RESULT_PROTOCOL`` asks every agent for one).
3. The agent produced no output at all.
4. The step's ``success_criteria`` (when given as a mapping) does not hold.

Missing ``output_mapping`` fields are checked by the caller, which also owns
the structured-output extraction they depend on.
"""
from __future__ import annotations

import re
from typing import Any

STATUS_KEY = "step_status"
STATUS_REASON_KEYS = ("step_error", "step_reason")

# Failures only a person can fix (a missing permission or credential, a
# decision that is not the agent's): retrying the agent cannot help.
NEEDS_HUMAN_STATUSES = frozenset({"needs_human", "needs-human", "blocked"})
FAILED_STATUSES = frozenset({"failed", "failure", "fail", "error"}) | NEEDS_HUMAN_STATUSES
OK_STATUSES = frozenset({"ok", "success", "succeeded", "done", "completed", "pass", "passed"})

# Stop reasons of an ACP turn that mean the agent did not finish its answer.
FAILED_STOP_REASONS = frozenset({"refusal", "max_tokens", "max_turn_requests"})

# Keys an agent runtime adds next to the answer; none of them is the answer.
_META_KEYS = frozenset({
    "token_usage", "meta_token_usage", "workspace", "workspace_s3_path", "stop_reason",
})

_MARKER_RE = re.compile(
    r"^[ \t>*_`]*STEP_STATUS[ \t*_`]*:[ \t*_`]*(?P<status>[A-Za-z_-]+)[ \t*_`]*(?:[:\-–—][ \t]*(?P<reason>.*?))?[ \t*_`]*$",
    re.IGNORECASE | re.MULTILINE,
)

RESULT_PROTOCOL = (
    "\n\n## Step result\n\n"
    "Finish your reply with one line saying whether you did what the task asked:\n"
    "`STEP_STATUS: ok`, or `STEP_STATUS: failed: <one-line reason>` when you could not "
    "(a tool or MCP server you needed was unavailable, access was denied, a check you were "
    "asked to pass did not pass). Never report ok for work you did not do.\n"
    "When what stops you is something only a person can fix (a permission or credential "
    "you lack, such as a token that may not change `.github/workflows/`, or a decision "
    "that is not yours), report `STEP_STATUS: needs_human: <what the person must do>` "
    "instead: a retry would fail the same way. Leave your finished work in place and say "
    "where it is (pushed commits, a patch file)."
)

RESULT_PROTOCOL_STRUCTURED = (
    "\n\nAlso include `step_status`: `\"ok\"`, or `\"failed\"` together with `step_error` "
    "(one line) when you could not do what the task asked. Never report ok for work you did "
    "not do. When only a person can fix what stops you (a permission or credential you lack, "
    "a decision that is not yours), use `\"needs_human\"` instead of `\"failed\"`, with "
    "`step_error` saying what the person must do: a retry would fail the same way."
)


class AgentStepFailed(RuntimeError):
    """The agent ran but did not achieve the step.

    ``mapped_result`` is the part of the agent's output that maps to workflow
    state (what the UI shows next to the failure); ``reason`` the short cause.
    """

    def __init__(self, message: str, *, reason: str, mapped_result: dict[str, Any] | None = None,
                 needs_human: bool = False) -> None:
        super().__init__(message)
        self.reason = reason
        self.mapped_result: dict[str, Any] = mapped_result or {}
        # The agent said only a person can fix this: do not retry it.
        self.needs_human = needs_human


def result_protocol(structured: bool) -> str:
    """The instruction appended to an agent step's system prompt."""
    return RESULT_PROTOCOL_STRUCTURED if structured else RESULT_PROTOCOL


def strip_status_lines(text: str) -> str:
    """*text* without ``STEP_STATUS:`` lines (so JSON/YAML in it still parses)."""
    return _MARKER_RE.sub("", text).strip()


def extract_status(raw_output: dict[str, Any]) -> tuple[dict[str, Any], str | None, str | None]:
    """The agent's self-reported status, and its output without the marker.

    Returns ``(output, status, reason)``; ``status`` is lower-cased, ``None``
    when the agent reported nothing. A structured ``step_status`` wins over a
    marker line; of several marker lines the last one counts.
    """
    if not isinstance(raw_output, dict):
        return raw_output, None, None
    status: str | None = None
    reason: str | None = None
    out = dict(raw_output)
    text = out.get("result")
    if isinstance(text, str):
        matches = list(_MARKER_RE.finditer(text))
        if matches:
            last = matches[-1]
            status = last.group("status").strip().lower()
            reason = (last.group("reason") or "").strip() or None
            out["result"] = strip_status_lines(text)
    value = out.get(STATUS_KEY)
    if isinstance(value, str) and value.strip():
        status = value.strip().lower()
        reason = next(
            (str(out[k]).strip() for k in STATUS_REASON_KEYS if out.get(k)),
            reason,
        )
    return out, status, reason


def _blank(value: Any) -> bool:
    if value is None:
        return True
    if isinstance(value, str):
        return value.strip() in ("", "(no output)", "None", "null")
    if isinstance(value, (list, dict, tuple, set)):
        return len(value) == 0
    return False


def is_empty_output(raw_output: dict[str, Any]) -> bool:
    """Whether the agent's output carries nothing besides runtime metadata."""
    answer = {k: v for k, v in raw_output.items() if k not in _META_KEYS and k != STATUS_KEY}
    return all(_blank(v) for v in answer.values())


def criteria_text(criteria: Any) -> str | None:
    """The free-text part of ``success_criteria`` -- what the meta-LLM is given."""
    if isinstance(criteria, str):
        return criteria or None
    if isinstance(criteria, dict):
        text = criteria.get("llm") or criteria.get("description")
        return str(text) if text else None
    return None


def check_criteria(criteria: Any, output: dict[str, Any]) -> list[str]:
    """Violations of a structured ``success_criteria`` against the agent's output.

    ``criteria`` (a string is meta-LLM text only and checks nothing here):

    - ``required``: keys that must be present and non-empty;
    - ``equals``: ``{key: value}`` that must match (strings compare
      case-insensitively);
    - ``matches``: ``{key: regex}`` searched in the value's text.

    Keys name fields of the agent's output, the same names ``output_mapping``
    maps from (``result`` is the reply text of an agent without structured
    output).
    """
    if not isinstance(criteria, dict):
        return []
    problems: list[str] = []
    for key in _as_list(criteria.get("required")):
        if _blank(output.get(key)):
            problems.append(f"'{key}' is missing or empty")
    for key, want in (criteria.get("equals") or {}).items():
        got = output.get(key)
        if isinstance(want, str) and isinstance(got, str):
            ok = got.strip().lower() == want.strip().lower()
        else:
            ok = got == want
        if not ok:
            problems.append(f"'{key}' is {got!r}, expected {want!r}")
    for key, pattern in (criteria.get("matches") or {}).items():
        value = output.get(key)
        text = value if isinstance(value, str) else ("" if value is None else str(value))
        try:
            found = re.search(str(pattern), text) is not None
        except re.error as exc:
            problems.append(f"'{key}': invalid pattern {pattern!r} ({exc})")
            continue
        if not found:
            problems.append(f"'{key}' does not match {pattern!r}")
    return problems


def required_output_keys(step: dict[str, Any]) -> list[str]:
    """Agent output keys the step cannot do without.

    ``success_criteria.required`` when given, else every ``output_mapping``
    key: the output protocol tells the agent it MUST return all of them.
    """
    criteria = step.get("success_criteria")
    if isinstance(criteria, dict) and criteria.get("required") is not None:
        return _as_list(criteria.get("required"))
    return list((step.get("output_mapping") or {}).keys())


def validate_criteria_definition(criteria: Any) -> str | None:
    """A definition error in ``success_criteria``, or None."""
    if criteria is None or isinstance(criteria, str):
        return None
    if not isinstance(criteria, dict):
        return "success_criteria must be a string (meta-LLM) or a mapping"
    unknown = set(criteria) - {"required", "equals", "matches", "llm", "description"}
    if unknown:
        return f"success_criteria has unknown key(s) {sorted(unknown)} (required, equals, matches, llm)"
    if criteria.get("equals") is not None and not isinstance(criteria["equals"], dict):
        return "success_criteria.equals must be a mapping"
    if criteria.get("matches") is not None and not isinstance(criteria["matches"], dict):
        return "success_criteria.matches must be a mapping"
    for key, pattern in (criteria.get("matches") or {}).items():
        try:
            re.compile(str(pattern))
        except re.error as exc:
            return f"success_criteria.matches.{key}: invalid pattern ({exc})"
    return None


def deterministic_failure(step: dict[str, Any], raw_output: Any, status: str | None,
                          reason: str | None) -> str | None:
    """Why the step failed by rules 1-4 of this module, or None."""
    if not isinstance(raw_output, dict):
        return None
    stop = raw_output.get("stop_reason")
    if stop in FAILED_STOP_REASONS:
        return f"the agent's turn ended with stop reason '{stop}' before it finished"
    if status in NEEDS_HUMAN_STATUSES:
        return f"the agent needs a person: {reason or 'no reason given'}"
    if status in FAILED_STATUSES:
        return f"the agent reported failure: {reason or 'no reason given'}"
    if is_empty_output(raw_output):
        return "the agent produced no output"
    problems = check_criteria(step.get("success_criteria"), raw_output)
    if problems:
        return "success_criteria not met: " + "; ".join(problems)
    return None


def _as_list(value: Any) -> list[str]:
    if value is None:
        return []
    if isinstance(value, str):
        return [value]
    return [str(v) for v in value]
