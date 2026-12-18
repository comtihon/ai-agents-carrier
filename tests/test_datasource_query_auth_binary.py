"""``query`` auth (secret as a query-string argument) and binary responses.

Google Static Maps takes its API key only as ``?key=`` and answers with a PNG,
so a data source for it needs both: a secret that goes into the URL without
ever being echoed from it, and a response that is not JSON.
"""
from __future__ import annotations

import base64
import hashlib
import json
import logging
import tempfile

import httpx
import pytest
from pydantic import TypeAdapter, ValidationError

from app.core.config import Settings
from app.core.secrets import SecretProvider
from app.domain.models.data_source_definition import (
    AnyDataSourceAuth,
    DataSourceDefinition,
    QueryAuth,
)
from app.domain.models.datastream import as_data_ref
from app.infrastructure.auth import datasource_secrets as ds
from app.infrastructure.auth.config_secrets import resolve_auth_from_config
from app.infrastructure.datasources import executor as executor_mod
from app.infrastructure.datasources.datastream import LocalDiskStreamStore
from app.infrastructure.datasources.executor import (
    BINARY_MARKER,
    DataSourceExecutor,
    build_auth_headers,
    build_auth_query,
    is_binary_record,
)
from app.infrastructure.net.egress import EgressBlockedError
from app.infrastructure.net.redact import REDACTED, redact_url_params
from app.infrastructure.net.secret_binding import bind_on_save, check_secret_target

SECRET = "maps-key-0123456789-do-not-leak"
PNG = b"\x89PNG\r\n\x1a\n" + bytes(range(256)) * 8


def _source(auth: dict | None = None, **extra) -> DataSourceDefinition:
    return DataSourceDefinition.model_validate({
        "id": "google-maps",
        "name": "Google Maps",
        "base_url": "https://maps.googleapis.com/maps/api",
        "auth": auth or {"type": "query", "param_name": "key", "value": SECRET,
                         "bound_host": "maps.googleapis.com"},
        "operations": [{
            "name": "static_map",
            "method": "GET",
            "path": "staticmap",
            "params": [
                {"name": "center", "required": True},
                {"name": "zoom", "type": "number", "required": False},
                {"name": "key", "required": False},
            ],
        }],
        **extra,
    })


def _executor() -> DataSourceExecutor:
    return DataSourceExecutor(stream_store=LocalDiskStreamStore(tempfile.mkdtemp()))


@pytest.fixture
def mock_http(monkeypatch):
    """Route the executor's httpx client to a handler; record every request."""
    state: dict = {"requests": [], "handler": None}

    def transport_handler(request: httpx.Request) -> httpx.Response:
        state["requests"].append(request)
        return state["handler"](request)

    real_client = httpx.AsyncClient

    def _client(*args, **kwargs):
        kwargs["transport"] = httpx.MockTransport(transport_handler)
        return real_client(*args, **kwargs)

    monkeypatch.setattr(executor_mod.httpx, "AsyncClient", _client)
    return state


def _png(request: httpx.Request) -> httpx.Response:
    return httpx.Response(200, content=PNG, headers={"content-type": "image/png"})


# ── model ───────────────────────────────────────────────────────────────────


def test_query_auth_parses_and_needs_a_secret_source():
    auth = TypeAdapter(AnyDataSourceAuth).validate_python(
        {"type": "query", "param_name": "key", "secret_ref": "maps-key"}
    )
    assert isinstance(auth, QueryAuth) and auth.secret_ref == "maps-key"
    with pytest.raises(ValidationError):
        TypeAdapter(AnyDataSourceAuth).validate_python({"type": "query", "param_name": "key"})
    with pytest.raises(ValidationError):
        TypeAdapter(AnyDataSourceAuth).validate_python(
            {"type": "query", "param_name": "key&x=1", "value": "v"}
        )


def test_query_auth_is_host_bound_on_save():
    defn = _source({"type": "query", "param_name": "key", "value": SECRET})
    bound = bind_on_save(defn, None)
    assert bound.auth.bound_host == "maps.googleapis.com"
    check_secret_target(bound.auth, "https://maps.googleapis.com/maps/api/staticmap")
    with pytest.raises(EgressBlockedError):
        check_secret_target(bound.auth, "https://evil.example/staticmap")


# ── request path ────────────────────────────────────────────────────────────


async def test_secret_goes_into_the_query_string_not_a_header():
    auth = QueryAuth(param_name="key", value=SECRET)
    assert await build_auth_headers(auth, url="https://maps.googleapis.com/") == {}
    assert await build_auth_query(auth, url="https://maps.googleapis.com/") == {"key": SECRET}


async def test_png_response_becomes_one_binary_record(mock_http):
    mock_http["handler"] = _png
    executor = _executor()
    ref_state = await executor.execute(_source(), "static_map", {"center": "52.5,13.4", "zoom": 20})

    sent = mock_http["requests"][0]
    assert sent.url.params["key"] == SECRET
    assert sent.url.params["center"] == "52.5,13.4"
    assert "x-goog-api-key" not in {k.lower() for k in sent.headers}

    ref = as_data_ref(ref_state)
    assert ref is not None and ref.shape == "value" and ref.items == 1
    # The ref that enters run state carries a capped preview, not the image.
    assert len(json.dumps(ref_state)) < 2000

    record = await executor.stream_store.read_all(ref, max_bytes=0)
    assert is_binary_record(record)
    assert record[BINARY_MARKER] is True
    assert record["content_type"] == "image/png"
    assert record["bytes"] == len(PNG)
    assert record["sha256"] == hashlib.sha256(PNG).hexdigest()
    assert base64.b64decode(record["data_base64"]) == PNG


async def test_caller_cannot_replace_the_auth_param(mock_http):
    mock_http["handler"] = _png
    await _executor().execute(_source(), "static_map", {"center": "1,2", "key": "attacker"})
    assert mock_http["requests"][0].url.params.get_list("key") == [SECRET]


async def test_json_responses_are_parsed_as_before(mock_http):
    mock_http["handler"] = lambda r: httpx.Response(
        200, content=b'{"status": "OK"}', headers={"content-type": "text/plain; charset=utf-8"}
    )
    assert await _executor().execute_value(_source(), "static_map", {"center": "1,2"}) == {"status": "OK"}
    mock_http["handler"] = lambda r: httpx.Response(200, json={"status": "OK"})
    assert await _executor().execute_value(_source(), "static_map", {"center": "1,2"}) == {"status": "OK"}


async def test_binary_response_over_the_cap_is_refused(mock_http, monkeypatch):
    monkeypatch.setattr(executor_mod, "BINARY_RESPONSE_MAX_BYTES", 100)
    mock_http["handler"] = _png
    with pytest.raises(ValueError, match="binary response"):
        await _executor().execute(_source(), "static_map", {"center": "1,2"})


async def test_error_and_logs_never_carry_the_secret(mock_http, caplog):
    mock_http["handler"] = lambda r: httpx.Response(403, text="The provided API key is invalid.")
    source = _source(retries={"attempts": 2, "backoff": 0})
    caplog.set_level(logging.DEBUG)
    with pytest.raises(httpx.HTTPStatusError) as info:
        await _executor().execute(source, "static_map", {"center": "1,2"})

    assert info.value.response.status_code == 403
    assert SECRET not in str(info.value)
    assert SECRET not in str(info.value.request.url)
    assert f"key={REDACTED}" in str(info.value)
    assert info.value.__cause__ is None and info.value.__suppress_context__
    # httpx's own "HTTP Request: GET <url>" line and the retry warning.
    assert any("HTTP Request" in r.getMessage() for r in caplog.records)
    assert SECRET not in caplog.text
    for record in caplog.records:
        assert SECRET not in record.getMessage()


# ── stored references (DATASOURCE_SECRET_STORAGE=protected) ────────────────


@pytest.fixture
def protected(monkeypatch):
    s = Settings(
        DATASOURCE_SECRET_STORAGE="protected",
        SECRET_HOST_BINDINGS=json.dumps({"maps-key": ["maps.googleapis.com"]}),
    )
    import app.core.config as cfg
    import app.infrastructure.auth.config_secrets as cs

    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    monkeypatch.setattr(ds, "get_settings", lambda: s)
    monkeypatch.setattr(cs, "get_settings", lambda: s)
    ds._set_ref_provider(SecretProvider(
        source="gsm", refs={}, project="p", environ={},
        fetcher=lambda v: {"projects/p/secrets/maps-key/versions/latest": SECRET}[v],
    ))
    yield s
    ds._set_ref_provider(None)


def test_write_path_stores_the_reference(protected):
    stored = resolve_auth_from_config(
        {"type": "query", "param_name": "key", "secret_ref": "maps-key"},
        protected, "https://maps.googleapis.com/maps/api",
    )
    assert stored == {"type": "query", "param_name": "key", "secret_ref": "maps-key", "value": ""}


def test_write_path_refuses_an_unbound_host(protected):
    from app.infrastructure.auth.config_secrets import AuthFromConfigError

    with pytest.raises(AuthFromConfigError):
        resolve_auth_from_config(
            {"type": "query", "param_name": "key", "secret_ref": "maps-key"},
            protected, "https://evil.example/api",
        )


async def test_request_path_resolves_the_reference(protected, mock_http):
    mock_http["handler"] = _png
    source = _source({"type": "query", "param_name": "key", "secret_ref": "maps-key",
                      "bound_host": "maps.googleapis.com"})
    assert SECRET not in source.model_dump_json()
    await _executor().execute(source, "static_map", {"center": "1,2"})
    assert mock_http["requests"][0].url.params["key"] == SECRET
    with pytest.raises(ds.DatasourceSecretError):
        await build_auth_query(source.auth, url="https://evil.example/")


# ── REST API redaction ──────────────────────────────────────────────────────


def test_rest_api_redacts_and_preserves_the_value():
    from app.api.routes.datasources import _merge_auth_secrets, _redact_secrets
    from app.infrastructure.auth.config_secrets import REDACTED_SECRET

    stored = bind_on_save(_source(), None).model_dump(mode="json")
    shown = _redact_secrets(json.loads(json.dumps(stored)))
    assert shown["auth"]["value"] == REDACTED_SECRET
    assert shown["auth"]["param_name"] == "key"
    assert SECRET not in json.dumps(shown)

    # The UI sends the redacted block back on an unrelated edit: the stored
    # value (and its host binding) survives.
    merged = _merge_auth_secrets(dict(shown["auth"]), stored)
    assert merged["value"] == SECRET
    assert merged["bound_host"] == "maps.googleapis.com"


# ── URL scrubbing ───────────────────────────────────────────────────────────


def test_redact_url_params():
    url = f"https://maps.googleapis.com/maps/api/staticmap?center=1%2C2&key={SECRET}&zoom=20"
    assert redact_url_params(url) == (
        f"https://maps.googleapis.com/maps/api/staticmap?center=1%2C2&key={REDACTED}&zoom=20"
    )
    assert redact_url_params(f"for url '{url}'") == f"for url '{redact_url_params(url)}'"
    assert redact_url_params("https://h/x?monkey=1") == "https://h/x?monkey=1"


async def test_custom_param_name_is_scrubbed_once_used():
    auth = QueryAuth(param_name="partner_secret_xyz", value=SECRET)
    await build_auth_query(auth, url="https://h.example/")
    assert SECRET not in redact_url_params(f"https://h.example/?partner_secret_xyz={SECRET}")


# ── datasources MCP: an agent sees the image ────────────────────────────────


async def test_mcp_tool_returns_an_image_and_reads_small_results_back(mock_http):
    from app.api.mcp.datasources_server import build_datasources_mcp, rebuild_datasource_tools
    from tests.test_datasources_api import InMemoryDataSourceBackend

    backend = InMemoryDataSourceBackend()
    await backend.create(_source())

    class _Container:
        data_source_backend = backend
        data_source_executor = _executor()

    mcp = build_datasources_mcp()
    await rebuild_datasource_tools(mcp, backend, lambda: _Container)

    mock_http["handler"] = _png
    result = await mcp.call_tool("ds_google-maps_static_map", {"center": "1,2"})
    content = result[0] if isinstance(result, tuple) else result
    kinds = [c.type for c in content]
    assert kinds == ["text", "image"]
    assert content[1].mimeType == "image/png"
    assert base64.b64decode(content[1].data) == PNG
    meta = json.loads(content[0].text)
    assert meta["bytes"] == len(PNG) and "data_base64" not in meta

    # A small JSON result is returned as data, not as a "too large" summary.
    mock_http["handler"] = lambda r: httpx.Response(200, json={"status": "OK"})
    result = await mcp.call_tool("ds_google-maps_static_map", {"center": "1,2"})
    content = result[0] if isinstance(result, tuple) else result
    assert json.loads(content[0].text) == {"status": "OK"}
