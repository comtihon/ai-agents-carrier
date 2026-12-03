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
