"""Report carrier's own errors to Sentry (opt-in with ``SENTRY_DSN``).

Not the Sentry *integration* (``app.infrastructure.sentry``), which reads and
updates issues for workflows: this sends carrier's unhandled exceptions and
ERROR log records as events to a Sentry project.

carrier holds LLM keys, GitHub/Sentry tokens, KMS ciphertext and grants, so an
event or trace leaves the process only after scrubbing:

* user information, request bodies and local variables are disabled;
* credential headers, cookies and query strings are dropped from the request;
* every string in the event (messages, exception values, breadcrumbs, extra,
  tags) goes through the secret masker (the values carrier knows), the
  shape-based redactor and the URL query-parameter scrubber.

Only the FastAPI/Starlette and logging integrations are enabled on top of the
SDK defaults; the auto-enabled ones (httpx, pymongo, LangChain, ...) stay off
so that prompts, queries and outbound URLs are not collected.
"""
from __future__ import annotations

import logging
import re
from importlib.metadata import PackageNotFoundError, version
from typing import Any

from app.infrastructure.net.redact import redact_text, redact_url_params
from app.infrastructure.net.secret_mask import get_secret_masker

logger = logging.getLogger(__name__)

_PACKAGE = "ai-agents-carrier"

# Request header names whose value is (or carries) a credential.
_CREDENTIAL_HEADER = re.compile(
    r"authorization|cookie|api[-_]?key|token|secret|password|signature|session|"
    r"sentry-hook|x-hub|x-goog|x-amz",
    re.IGNORECASE,
)
# Request fields that are dropped whole: bodies, cookies and query strings.
_DROPPED_REQUEST_FIELDS = ("data", "cookies", "query_string", "env")

_initialised = False


def carrier_version() -> str | None:
    """The installed carrier version, or ``None`` when not installed."""
    try:
        return version(_PACKAGE)
    except PackageNotFoundError:
        return None


def _scrub_text(text: str) -> str:
    text = get_secret_masker().mask_text(text)
    text = redact_text(text)
    return redact_url_params(text)


def _scrub(value: Any) -> Any:
    """*value* with every string scrubbed, recursively (keys included)."""
    if isinstance(value, str):
        return _scrub_text(value)
    if isinstance(value, dict):
        return {(_scrub_text(k) if isinstance(k, str) else k): _scrub(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_scrub(v) for v in value]
    if isinstance(value, tuple):
        return tuple(_scrub(v) for v in value)
    return value


def _scrub_headers(headers: Any) -> Any:
    if isinstance(headers, dict):
        return {k: v for k, v in headers.items() if not _CREDENTIAL_HEADER.search(str(k))}
    if isinstance(headers, list):
        # [[name, value], ...] form
        return [
            h for h in headers
            if not (isinstance(h, (list, tuple)) and h and _CREDENTIAL_HEADER.search(str(h[0])))
        ]
    return headers


def scrub_event(event: dict[str, Any], hint: dict[str, Any] | None = None) -> dict[str, Any] | None:
    """``before_send``: strip credentials and known secrets from *event*.

    Never raises: an event that cannot be scrubbed is dropped, not sent raw.
    """
    try:
        request = event.get("request")
        if isinstance(request, dict):
            for field in _DROPPED_REQUEST_FIELDS:
                request.pop(field, None)
            if "headers" in request:
                request["headers"] = _scrub_headers(request["headers"])
        # Frame variables are disabled; drop any that an integration might still attach.
        for exc in (event.get("exception") or {}).get("values") or []:
            frames = ((exc or {}).get("stacktrace") or {}).get("frames") or []
            for frame in frames:
                if isinstance(frame, dict):
                    frame.pop("vars", None)
        return _scrub(event)
    except Exception:  # noqa: BLE001 — never send an unscrubbed event
        logger.warning("error reporting: dropping an event that could not be scrubbed")
        return None


def scrub_breadcrumb(crumb: dict[str, Any], hint: dict[str, Any] | None = None) -> dict[str, Any] | None:
    """``before_breadcrumb``: the same scrubbing for breadcrumbs."""
    try:
        return _scrub(crumb)
    except Exception:  # noqa: BLE001
        return None


def _scrub_span(span: dict[str, Any], hint: dict[str, Any]) -> dict[str, Any]:
    """Scrub the name and attributes the SDK lets before_send_span replace."""
    header_prefix = "http.request.header."
    try:
        attributes = {
            key: value
            for key, value in span["attributes"].items()
            if not (key.startswith(header_prefix) and _CREDENTIAL_HEADER.search(key[len(header_prefix):]))
        }
        return {**span, "name": _scrub_text(span["name"]), "attributes": _scrub(attributes)}
    except Exception:  # noqa: BLE001 — None or raising would send the original span
        return {**span, "name": "[Filtered]", "attributes": {}}


def init_error_reporting(settings: Any) -> bool:
    """Initialise the Sentry SDK once when ``SENTRY_DSN`` is set.

    Returns whether reporting is on. Without a DSN this does nothing (and
    does not import the SDK). A broken DSN logs a warning and leaves
    reporting off: error reporting must never stop carrier from starting.
    """
    global _initialised
    if _initialised:
        return True
    try:
        dsn = (getattr(settings, "sentry_dsn", None) or "").strip()
    except Exception:  # noqa: BLE001 — an unreadable secret reference = off
        logger.warning("error reporting: SENTRY_DSN could not be read; reporting is off")
        return False
    if not dsn:
        return False
    try:
        import sentry_sdk
        from sentry_sdk.integrations.fastapi import FastApiIntegration
        from sentry_sdk.integrations.logging import LoggingIntegration
        from sentry_sdk.integrations.starlette import StarletteIntegration

        sdk_options: dict[str, Any]
        if sentry_sdk.VERSION.startswith("2."):
            logging_integration = LoggingIntegration(level=logging.INFO, event_level=logging.ERROR)
            sdk_options = {
                "send_default_pii": False,
                "include_local_variables": False,
                "before_send_transaction": scrub_event,
            }
        else:
            logging_integration = LoggingIntegration(
                breadcrumb_level=logging.INFO,
                event_level=logging.ERROR,
                level=None,
            )
            sdk_options = {
                "attach_stacktrace": False,
                "data_collection": {
                    "user_info": False,
                    "http_bodies": [],
                    "stack_frame_variables": False,
                    "cookies": {"mode": "off"},
                    "url_query_params": {"mode": "off"},
                    "http_headers": {
                        "request": {
                            "mode": "denylist",
                            "terms": ["forwarded", "-ip", "remote-", "via", "-user"],
                        },
                    },
                    "gen_ai": {"inputs": False, "outputs": False},
                    "mcp": {"inputs": False, "outputs": False},
                    "graphql": {"document": False, "variables": False},
                    "database_query_data": False,
                    "queues": False,
                },
                "before_send_span": _scrub_span,
            }

        sample_rate = float(settings.sentry_traces_sample_rate or 0.0)
        sentry_sdk.init(
            dsn=dsn,
            environment=(settings.sentry_environment or "production").strip(),
            release=(settings.sentry_release or "").strip() or carrier_version(),
            traces_sample_rate=sample_rate,
            # A zero rate still inherits the upstream sampling decision.
            traces_sampler=None if sample_rate else lambda _: 0.0,
            max_request_body_size="never",
            auto_enabling_integrations=False,
            integrations=[
                StarletteIntegration(),
                FastApiIntegration(),
                logging_integration,
            ],
            before_send=scrub_event,
            before_breadcrumb=scrub_breadcrumb,
            **sdk_options,
        )
    except Exception as exc:  # noqa: BLE001 — reporting is optional
        logger.warning("error reporting: Sentry SDK init failed (%s); reporting is off", type(exc).__name__)
        return False
    _initialised = True
    logger.info("error reporting: Sentry enabled (environment=%s)", settings.sentry_environment)
    return True


__all__ = [
    "carrier_version",
    "init_error_reporting",
    "scrub_breadcrumb",
    "scrub_event",
]
