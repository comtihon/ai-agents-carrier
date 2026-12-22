"""Opt-in Sentry error reporting: off without a DSN, scrubs every event."""
from __future__ import annotations

import logging
import sys
from types import SimpleNamespace
from typing import Any

import pytest
import sentry_sdk
from fastapi import FastAPI, Request
from httpx import ASGITransport, AsyncClient
from sentry_sdk.envelope import Envelope
from sentry_sdk.transport import Transport

from app.infrastructure import error_reporting
from app.infrastructure.net.secret_mask import MASK, get_secret_masker

_SECRET = "sk-unit-test-error-reporting-0123456789"
_DSN = "https://publickey@o0.ingest.sentry.io/0"


def _settings(**overrides: Any) -> SimpleNamespace:
    base = {
        "sentry_dsn": None,
        "sentry_environment": "production",
        "sentry_release": None,
        "sentry_traces_sample_rate": 0.0,
    }
    base.update(overrides)
    return SimpleNamespace(**base)


@pytest.fixture(autouse=True)
def _reset(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(error_reporting, "_initialised", False)


def test_init_is_noop_without_dsn(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[dict[str, Any]] = []

    monkeypatch.setattr(sentry_sdk, "init", lambda **kw: calls.append(kw))
    assert error_reporting.init_error_reporting(_settings()) is False
    assert error_reporting.init_error_reporting(_settings(sentry_dsn="   ")) is False
    assert calls == []


def test_init_with_dsn_uses_private_defaults(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[dict[str, Any]] = []

    monkeypatch.setattr(sentry_sdk, "init", lambda **kw: calls.append(kw))
    assert error_reporting.init_error_reporting(_settings(sentry_dsn=_DSN)) is True
    # Idempotent: a second create_app() does not re-initialise.
    assert error_reporting.init_error_reporting(_settings(sentry_dsn=_DSN)) is True
    assert len(calls) == 1
    kw = calls[0]
    assert kw["dsn"] == _DSN
    assert kw["max_request_body_size"] == "never"
    assert kw["auto_enabling_integrations"] is False
    assert kw["traces_sample_rate"] == 0.0
    assert kw["environment"] == "production"
    assert kw["release"] == error_reporting.carrier_version()
    assert kw["before_send"] is error_reporting.scrub_event
    assert kw["before_breadcrumb"] is error_reporting.scrub_breadcrumb


@pytest.mark.parametrize(("sample_rate", "sampled_parent"), [(0.0, False), (0.0, True), (1.0, False)])
async def test_real_sdk_reports_scrubbed_errors_and_optional_traces(
    monkeypatch: pytest.MonkeyPatch, sample_rate: float, sampled_parent: bool,
    caplog: pytest.LogCaptureFixture,
) -> None:
    envelopes: list[Envelope] = []

    class MemoryTransport(Transport):
        def capture_envelope(self, envelope: Envelope) -> None:
            envelopes.append(envelope)

    monkeypatch.setattr(sentry_sdk.client, "make_transport", MemoryTransport)
    with sentry_sdk.isolation_scope():
        scope = sentry_sdk.get_global_scope()
        monkeypatch.setattr(scope, "client", scope.client)
        assert error_reporting.init_error_reporting(
            _settings(sentry_dsn=_DSN, sentry_traces_sample_rate=sample_rate)
        )
        sdk_client = sentry_sdk.get_client()
        assert {"fastapi", "starlette", "logging"} <= sdk_client.integrations.keys()
        assert {"httpx", "pymongo", "langchain", "mcp"}.isdisjoint(sdk_client.integrations)

        app = FastAPI()
        route_logger = logging.getLogger(__name__)
        caplog.set_level(logging.INFO, logger=route_logger.name)
        get_secret_masker().add(_SECRET)

        @app.post("/report")
        async def report(request: Request) -> None:
            await request.json()
            route_logger.info("breadcrumb %s", _SECRET)
            route_logger.error("error log %s", _SECRET)
            raise RuntimeError(f"unhandled error {_SECRET}")

        try:
            transport = ASGITransport(app=app, raise_app_exceptions=False)
            async with AsyncClient(transport=transport, base_url="http://carrier.test") as http:
                headers = {
                    "Cookie": "example=private-cookie-value",
                    "X-Hub-Signature": "private-signature-value",
                    "User-Agent": f"test-agent {_SECRET}",
                }
                if sampled_parent:
                    headers["sentry-trace"] = "12345678901234567890123456789012-1234567890123456-1"
                response = await http.post(
                    "/report?search=private-query-value",
                    headers=headers,
                    json={"example": "private-body-value"},
                )
            assert response.status_code == 500
            sentry_sdk.flush()
        finally:
            sdk_client.close()

    items = [item for envelope in envelopes for item in envelope.items]
    events = [event for item in items if (event := item.get_event()) is not None]
    assert any(MASK in event.get("logentry", {}).get("formatted", "") for event in events)
    event = next(event for event in events if event.get("exception"))
    assert MASK in event["exception"]["values"][0]["value"]
    assert any(MASK in crumb.get("message", "") for crumb in event["breadcrumbs"]["values"])
    frames = event["exception"]["values"][0]["stacktrace"]["frames"]
    assert all("vars" not in frame for frame in frames)
    assert not any(item.type == "log" for item in items)
    traces = [item for item in items if item.type in {"span", "transaction"}]
    assert bool(traces) == bool(sample_rate)
    if traces:
        assert any(b"/report" in item.get_bytes() for item in traces)
    payload = b"\n".join(item.get_bytes() for item in items)
    for private_value in (
        _SECRET, "private-cookie-value", "private-signature-value", "private-body-value",
    ):
        assert private_value.encode() not in payload
    if not sentry_sdk.VERSION.startswith("2."):
        assert b"private-query-value" not in payload


def test_init_failure_leaves_reporting_off(monkeypatch: pytest.MonkeyPatch) -> None:
    def boom(**_: Any) -> None:
        raise ValueError("bad dsn")

    monkeypatch.setattr(sentry_sdk, "init", boom)
    assert error_reporting.init_error_reporting(_settings(sentry_dsn="not a dsn")) is False
    assert error_reporting._initialised is False


def test_release_override(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[dict[str, Any]] = []

    monkeypatch.setattr(sentry_sdk, "init", lambda **kw: calls.append(kw))
    error_reporting.init_error_reporting(
        _settings(sentry_dsn="https://k@o0.ingest.sentry.io/0", sentry_release="carrier@9.9.9",
                  sentry_environment="staging")
    )
    assert calls[0]["release"] == "carrier@9.9.9"
    assert calls[0]["environment"] == "staging"


def test_scrub_event_masks_secrets_and_drops_credentials() -> None:
    get_secret_masker().add(_SECRET)
    event = {
        "message": f"call failed with key {_SECRET}",
        "logentry": {"message": "token=%s", "params": [_SECRET], "formatted": f"token={_SECRET}"},
        "exception": {"values": [{
            "type": "HTTPStatusError",
            "value": f"401 for https://api.example.test/v1?key={'x' * 20}&q=1 using {_SECRET}",
            "stacktrace": {"frames": [{"function": "f", "vars": {"api_key": _SECRET}}]},
        }]},
        "breadcrumbs": {"values": [{"message": f"retry with {_SECRET}"}]},
        "extra": {"github": "ghp_" + "a" * 36},
        "request": {
            "url": "https://carrier.example.test/api/v1/runs",
            "headers": {
                "Authorization": "Bearer abc",
                "Cookie": "session=abc",
                "X-Api-Key": "abc",
                "User-Agent": "pytest",
            },
            "cookies": {"session": "abc"},
            "data": {"password": "hunter2hunter2"},
            "query_string": "token=abc",
        },
    }
    out = error_reporting.scrub_event(event, {})
    assert out is not None
    text = repr(out)
    assert _SECRET not in text
    assert "ghp_" not in text
    assert "x" * 20 not in text
    assert MASK in out["message"]
    assert out["request"]["headers"] == {"User-Agent": "pytest"}
    for field in ("cookies", "data", "query_string"):
        assert field not in out["request"]
    assert "vars" not in out["exception"]["values"][0]["stacktrace"]["frames"][0]


def test_scrub_event_list_headers() -> None:
    event = {"request": {"headers": [["authorization", "Bearer x"], ["accept", "*/*"]]}}
    out = error_reporting.scrub_event(event, {})
    assert out is not None
    assert out["request"]["headers"] == [["accept", "*/*"]]


def test_scrub_breadcrumb_masks_secret() -> None:
    get_secret_masker().add(_SECRET)
    crumb = {"category": "httplib", "data": {"url": f"https://x.test/?a={_SECRET}"}}
    out = error_reporting.scrub_breadcrumb(crumb, {})
    assert out is not None
    assert _SECRET not in repr(out)


def test_scrub_event_drops_event_it_cannot_scrub(monkeypatch: pytest.MonkeyPatch) -> None:
    def boom(_: Any) -> Any:
        raise RuntimeError("masker broke")

    monkeypatch.setattr(error_reporting, "_scrub", boom)
    assert error_reporting.scrub_event({"message": "x"}, {}) is None


def test_scrub_span_removes_data_if_masking_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    def boom(_: str) -> str:
        raise RuntimeError("masker broke")

    monkeypatch.setattr(error_reporting, "_scrub_text", boom)
    span = {"name": _SECRET, "attributes": {"example": _SECRET}, "trace_id": "id"}
    assert error_reporting._scrub_span(span, {}) == {
        "name": "[Filtered]", "attributes": {}, "trace_id": "id",
    }


def test_settings_defaults(monkeypatch: pytest.MonkeyPatch) -> None:
    from app.core.config import Settings

    for name in ("SENTRY_DSN", "SENTRY_ENVIRONMENT", "SENTRY_RELEASE", "SENTRY_TRACES_SAMPLE_RATE"):
        monkeypatch.delenv(name, raising=False)
    s = Settings(_env_file=None)
    assert s.sentry_dsn is None
    assert s.sentry_environment == "production"
    assert s.sentry_release is None
    assert s.sentry_traces_sample_rate == 0.0
    # The DSN is a backend-only secret: masked, never forwarded to agents.
    assert "sentry_dsn" in sys.modules["app.core.config"]._SECRET_FIELDS
    assert "SENTRY_DSN" in sys.modules["app.core.config"]._SYSTEM_ONLY_ALIASES
