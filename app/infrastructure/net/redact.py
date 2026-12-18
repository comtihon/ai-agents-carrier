"""Scrub credential-shaped values out of data before it is stored in run state.

Run state is readable by anyone who can see the run (Nov 2026: the attacker
read a stolen service-account token back out of a run's output). Nothing a
workflow legitimately needs looks like these, so the response of an outbound
call is scrubbed before it reaches the state.
"""
from __future__ import annotations

import re
from typing import Any

REDACTED = "[REDACTED]"

_PATTERNS = [
    re.compile(r"ya29\.[0-9A-Za-z_\-\.]{20,}"),                 # Google OAuth access token
    re.compile(r"1//[0-9A-Za-z_\-]{30,}"),                       # Google refresh token
    re.compile(r"sk-ant-[0-9A-Za-z_\-]{20,}"),                   # Anthropic
    re.compile(r"sk-or-v1-[0-9A-Fa-f]{32,}"),                    # OpenRouter
    re.compile(r"sk-(?:proj-)?[0-9A-Za-z_\-]{32,}"),             # OpenAI-style
    re.compile(r"AIza[0-9A-Za-z_\-]{35}"),                       # Google API key
    re.compile(r"gh[pousr]_[0-9A-Za-z]{36,}"),                   # GitHub tokens
    re.compile(r"github_pat_[0-9A-Za-z_]{40,}"),
    re.compile(r"xox[abposr]-[0-9A-Za-z\-]{10,}"),               # Slack
    re.compile(r"pat-(?:na|eu)1-[0-9a-f\-]{30,}"),               # HubSpot private app
    re.compile(r"AKIA[0-9A-Z]{16}"),                             # AWS access key id
    re.compile(
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        re.DOTALL,
    ),
]

# JSON keys whose value is a credential whatever it looks like.
_SECRET_KEYS = frozenset({
    "access_token", "id_token", "refresh_token", "private_key", "client_secret",
    "private_key_id", "secret_access_key", "aws_secret_access_key",
})


_JSON_SECRET_FIELD = re.compile(
    r'("(?:' + "|".join(sorted(_SECRET_KEYS)) + r')"\s*:\s*")((?:[^"\\]|\\.)+)(")',
    re.IGNORECASE,
)


def redact_text(text: str) -> str:
    text = _JSON_SECRET_FIELD.sub(lambda m: m.group(1) + REDACTED + m.group(3), text)
    for pattern in _PATTERNS:
        text = pattern.sub(REDACTED, text)
    return text


def redact(value: Any) -> Any:
    """Return *value* with credential-shaped strings replaced, recursively."""
    if isinstance(value, str):
        return redact_text(value)
    if isinstance(value, dict):
        return {
            k: (REDACTED if isinstance(k, str) and k.lower() in _SECRET_KEYS and v else redact(v))
            for k, v in value.items()
        }
    if isinstance(value, list):
        return [redact(v) for v in value]
    if isinstance(value, tuple):
        return tuple(redact(v) for v in value)
    return value


# ── secrets in URL query strings ────────────────────────────────────────────
#
# A ``query`` data source auth block puts its secret into the URL
# (``?key=<api key>``: Google Static Maps takes a key nowhere else).  A URL is
# exactly what ends up in places a header never does: httpx's own INFO log line
# for every request, the message of ``HTTPStatusError`` (which becomes a step's
# error in run state), a retry warning.  So the value of a secret-bearing query
# parameter is scrubbed from any text that may contain a URL.
#
# The names below are scrubbed always; ``register_secret_query_param`` adds the
# ``param_name`` of every ``query`` auth block the executor has used.

_DEFAULT_SECRET_QUERY_PARAMS = frozenset({
    "key", "api_key", "apikey", "api-key", "access_token", "token", "client_secret",
    "signature", "sig", "password", "auth", "secret",
})
_secret_query_params: set[str] = set(_DEFAULT_SECRET_QUERY_PARAMS)
_query_param_re: re.Pattern[str] | None = None


def register_secret_query_param(name: str) -> None:
    """Scrub the value of query parameter *name* from now on (case-insensitive)."""
    global _query_param_re
    name = (name or "").strip().lower()
    if name and name not in _secret_query_params:
        _secret_query_params.add(name)
        _query_param_re = None


def _query_pattern() -> re.Pattern[str]:
    global _query_param_re
    if _query_param_re is None:
        names = "|".join(re.escape(n) for n in sorted(_secret_query_params, key=len, reverse=True))
        # ?key=... or &key=... (also percent-encoded "&" as "%26"), up to the
        # next separator, quote, whitespace or fragment.
        _query_param_re = re.compile(
            r"((?:[?&]|%26|&amp;)(?:" + names + r")=)[^&\s'\"#<>]*",
            re.IGNORECASE,
        )
    return _query_param_re


def redact_url_params(text: str) -> str:
    """*text* with the value of every secret-bearing query parameter replaced."""
    if not text or "=" not in text:
        return text
    return _query_pattern().sub(lambda m: m.group(1) + REDACTED, text)


class SecretQueryParamFilter:
    """``logging`` filter that scrubs secret query parameters from a record.

    Installed on the ``httpx`` logger, whose INFO line for every request
    carries the full URL -- query string included.
    """

    def filter(self, record: Any) -> bool:  # noqa: A003 — logging.Filter protocol
        try:
            message = record.getMessage()
        except Exception:  # noqa: BLE001 — never let a filter break logging
            return True
        cleaned = redact_url_params(message)
        if cleaned != message:
            record.msg = cleaned
            record.args = None
        return True


_installed_filter: SecretQueryParamFilter | None = None


def install_url_log_filter(*logger_names: str) -> None:
    """Attach :class:`SecretQueryParamFilter` to the named loggers, once each."""
    import logging

    global _installed_filter
    if _installed_filter is None:
        _installed_filter = SecretQueryParamFilter()
    for name in logger_names or ("httpx", "httpcore"):
        lg = logging.getLogger(name)
        if _installed_filter not in lg.filters:
            lg.addFilter(_installed_filter)
