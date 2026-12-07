"""Dec 2026 incident follow-up: MCP audit lines, loopback-only static
datasources key, and save-time base_url checks."""
from __future__ import annotations

import ipaddress
import json
import logging

import httpx
import pytest
from httpx import ASGITransport, AsyncClient
from starlette.applications import Starlette
from starlette.responses import PlainTextResponse
from starlette.routing import Route

from app.api.app import _DatasourcesAuthWrapper
from app.api.mcp.datasources_server import (
    ScopedDatasourcesMCP,
    reset_current_grant,
    set_current_grant,
)
from app.api.mcp.management_server import build_management_mcp
from app.infrastructure.auth.authorization import (
    Subject,
    reset_current_subject,
    set_current_subject,
)
from app.infrastructure.auth.datasource_grant import DatasourceGrant
from app.infrastructure.net import egress
from app.infrastructure.net.egress import definition_url_error


def _audit_records(caplog) -> list[dict]:
    out = []
    for rec in caplog.records:
        msg = rec.getMessage()
        if msg.startswith("mcp_audit "):
            out.append(json.loads(msg[len("mcp_audit "):]))
    return out


# --- audit lines ------------------------------------------------------------

async def test_management_tool_call_is_audited_without_argument_values(caplog):
    mcp = build_management_mcp()

    async def create_thing(name: str, secret_token: str) -> str:
        return "created"

    mcp.add_tool(create_thing, name="create_thing")
    caplog.set_level(logging.INFO, logger="app.audit.mcp")
    await mcp.call_tool("create_thing", {"name": "x", "secret_token": "s3cr3t-value"})

    (record,) = _audit_records(caplog)
    assert record["server"] == "management"
    assert record["tool"] == "create_thing"
    assert record["caller"] == "static_key"
    assert record["outcome"] == "ok"
    assert record["arg_keys"] == ["name", "secret_token"]
    assert isinstance(record["duration_ms"], int)
    assert "s3cr3t-value" not in caplog.text


async def test_audit_names_the_user_and_flags_refusals(caplog):
    mcp = build_management_mcp()

    async def delete_thing() -> str:
        return "Not permitted: this operation requires the 'delete' permission"

    mcp.add_tool(delete_thing, name="delete_thing")
    caplog.set_level(logging.INFO, logger="app.audit.mcp")
    token = set_current_subject(Subject(id="u-1", email="a@example.com"))
    try:
        await mcp.call_tool("delete_thing", {})
    finally:
        reset_current_subject(token)

    (record,) = _audit_records(caplog)
    assert record["caller"] == "user"
    assert record["user_id"] == "u-1"
    assert record["outcome"] == "refused"


async def test_audit_records_errors(caplog):
    mcp = build_management_mcp()

    async def boom() -> str:
        raise RuntimeError("kaput")

    mcp.add_tool(boom, name="boom")
    caplog.set_level(logging.INFO, logger="app.audit.mcp")
    with pytest.raises(Exception):
        await mcp.call_tool("boom", {})
    (record,) = _audit_records(caplog)
    assert record["outcome"] == "error"


async def test_datasources_ungranted_call_is_audited_as_refused(caplog):
    mcp = ScopedDatasourcesMCP("datasources")

    async def crm__list() -> str:
        return "[]"

    mcp.add_tool(crm__list, name="crm__list")
    caplog.set_level(logging.INFO, logger="app.audit.mcp")
    grant = DatasourceGrant(
        run_id="run-1", agent_id="agent-1", grants={"other": ["op"]}, expires_at=2**31
    )
    token = set_current_grant(grant)
    try:
        with pytest.raises(Exception):
            await mcp.call_tool("crm__list", {})
    finally:
        reset_current_grant(token)

    (record,) = _audit_records(caplog)
    assert record["server"] == "datasources"
    assert record["caller"] == "grant"
    assert record["run_id"] == "run-1"
    assert record["outcome"] == "refused"


# --- static datasources key: loopback only ------------------------------------

def _inner_app() -> Starlette:
    async def ok(request):
        return PlainTextResponse("ok")

    return Starlette(routes=[Route("/{path:path}", ok, methods=["GET", "POST"])])


async def _post(wrapper, client_ip: str) -> int:
    transport = ASGITransport(app=wrapper, client=(client_ip, 4242))
    async with AsyncClient(transport=transport, base_url="http://test") as c:
        resp = await c.post("/datasources", headers={"Authorization": "Bearer secret"})
    return resp.status_code


async def test_static_datasources_key_refused_off_pod():
    wrapper = _DatasourcesAuthWrapper(
        _inner_app(), api_key="secret", oauth_enabled=True, static_key_loopback_only=True
    )
    assert await _post(wrapper, "10.16.0.8") == 401
    assert await _post(wrapper, "127.0.0.1") == 200


async def test_static_datasources_key_off_pod_allowed_when_flag_off():
    wrapper = _DatasourcesAuthWrapper(
        _inner_app(), api_key="secret", oauth_enabled=True, static_key_loopback_only=False
    )
    assert await _post(wrapper, "10.16.0.8") == 200


def test_loopback_only_defaults_to_strict():
    from app.core.config import Settings

    assert Settings().mcp_datasources_api_key_loopback_only is True


# --- save-time base_url validation ----------------------------------------------

@pytest.fixture
def fake_dns(monkeypatch):
    table = {"rebind.example": ["169.254.169.254"], "api.example": ["93.184.216.34"]}

    async def fake_resolve(host, port):
        try:
            return [ipaddress.ip_address(host.strip("[]"))]
        except ValueError:
            pass
        if host not in table:
            raise httpx.ConnectError(f"unknown {host}")
        return [ipaddress.ip_address(a) for a in table[host]]

    monkeypatch.setattr(egress, "_resolve", fake_resolve)
    monkeypatch.setattr(egress, "_settings_allowed_internal", lambda: ["rc-auto.internal"])
    table["rc-auto.internal"] = ["10.20.0.5"]


@pytest.mark.parametrize("url", [
    "http://169.254.169.254/computeMetadata/v1/",
    "http://metadata.google.internal/",
    "http://metadata/",
    "http://rebind.example/",
    "http://10.0.0.1/",
    "http://127.0.0.1:8000/",
    "http://0.0.0.0/",
    "http://[::ffff:169.254.169.254]/",
    "http://[fe80::1]/",
    "http://[fd00::1]/",
    "file:///etc/passwd",
])
async def test_definition_url_error_refuses_internal_targets(fake_dns, url):
    assert await definition_url_error("http", url)


@pytest.mark.parametrize("kind,url", [
    ("http", "https://api.example/v1"),
    ("http", "http://rc-auto.internal:8080/"),   # EGRESS_ALLOWED_INTERNAL_HOSTS
    ("http", "https://unresolvable.example/"),   # left to request time
    ("http", "https://{params.host}/x"),         # templated
    ("http", ""),
    ("bigquery", "http://169.254.169.254/"),     # no HTTP base_url for this kind
])
async def test_definition_url_error_allows(fake_dns, kind, url):
    assert await definition_url_error(kind, url) is None


async def test_rest_create_rejects_metadata_base_url(fake_dns):
    from tests.test_datasources_api import InMemoryDataSourceBackend, _build_container, _payload
    from app.api.app import create_app

    backend = InMemoryDataSourceBackend()
    app = create_app()
    app.state.container = _build_container(backend)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        resp = await c.post(
            "/api/v1/datasources",
            json=_payload(id="gmeta", base_url="http://169.254.169.254", auth={"type": "none"}),
        )
        assert resp.status_code == 422, resp.text
        assert "egress" in resp.text
        ok = await c.post("/api/v1/datasources", json=_payload(base_url="https://api.example"))
        assert ok.status_code == 201, ok.text
        upd = await c.put(
            "/api/v1/datasources/github", json={"base_url": "http://metadata.google.internal"}
        )
        assert upd.status_code == 422, upd.text
    assert await backend.get("gmeta") is None
