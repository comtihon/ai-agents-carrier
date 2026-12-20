"""gbrain configurable in the UI: precedence over env, secret storage, URL
rules, runtime reload of the client and of /mcp/brain."""
from __future__ import annotations

import json
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock

import pytest
from fastapi import HTTPException
from httpx import ASGITransport, AsyncClient

from app.api.app import _BrainAuthWrapper, create_app
from app.api.routes import integrations as routes
from app.core.config import Settings, get_settings
from app.domain.models.agent_definition import AgentDefinition
from app.infrastructure.auth.authorization import Subject, set_current_subject
from app.infrastructure.brain import integration as brain_integration
from app.infrastructure.brain.gbrain_client import BrainStatus, GbrainClient
from app.infrastructure.brain.integration import (
    GbrainIntegration,
    check_gbrain_url,
)
from app.infrastructure.integration_settings import (
    InMemoryIntegrationSettingsStore,
    IntegrationConfigError,
    IntegrationSecretError,
)
from app.infrastructure.net.egress import GuardedMcpTransport
from app.steps.agent_executor import _build_agent_config

KMS = "projects/p/locations/l/keyRings/r/cryptoKeys/k"
ENV_URL = "http://gbrain.gbrain.svc.cluster.local:3131/mcp"
ENV_KEY = "env-gbrain-key"
UI_KEY = "ui-gbrain-key"
INTERNAL = "gbrain.gbrain.svc.cluster.local"


def _fake_kms():
    async def encrypt(key: str, data: bytes, aad: bytes) -> bytes:
        return json.dumps({"k": key, "aad": aad.decode(), "d": data[::-1].decode()}).encode()

    async def decrypt(key: str, data: bytes, aad: bytes) -> bytes:
        blob = json.loads(data)
        if blob["k"] != key or blob["aad"] != aad.decode():
            raise PermissionError("bad aad")
        return blob["d"][::-1].encode()

    return encrypt, decrypt


def _settings(env: bool = False, **kw) -> Settings:
    base: dict = dict(
        mcp_datasources_enabled=False, GBRAIN_URL="", GBRAIN_API_KEY="",
        INTEGRATION_SECRET_KMS_KEY=KMS, EGRESS_ALLOWED_INTERNAL_HOSTS=INTERNAL,
        BRAIN_GRANT_SIGNING_KEY="signing-key",
    )
    if env:
        base.update(GBRAIN_URL=ENV_URL, GBRAIN_API_KEY=ENV_KEY, GBRAIN_TOOL_PREFIX="gbrain_",
                    GBRAIN_WRITE_NAMESPACE="carrier-env")
    base.update(kw)
    return Settings(**base)


def _ok_status(cfg):
    client = MagicMock()
    client.cfg = cfg
    client.status = AsyncMock(return_value=BrainStatus("ok"))
    return client


def _integration(settings=None, **kw):
    enc, dec = _fake_kms()
    store = InMemoryIntegrationSettingsStore()
    integ = GbrainIntegration(settings or _settings(), store, encrypt=enc, decrypt=dec, **kw)
    return integ, store


# ── precedence ───────────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_env_configuration_shown_without_key():
    integ, store = _integration(_settings(env=True), client_factory=_ok_status)
    view = await integ.describe()
    assert view["source"] == "env" and view["configured"] and view["editable"]
    assert view["url"] == ENV_URL and view["tool_prefix"] == "gbrain_"
    assert view["write_namespace"] == "carrier-env"
    assert view["api_key"] == "deployment" and ENV_KEY not in json.dumps(view)
    assert view["status"] == "ok" and store.doc is None


@pytest.mark.asyncio
async def test_ui_override_wins_and_delete_reverts_to_env():
    integ, store = _integration(_settings(env=True))
    await integ.save(
        {"url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}, "write_namespace": "team/x"},
        actor="admin",
    )
    cfg = await integ.config()
    assert (cfg.source, cfg.url, cfg.api_key, cfg.write_namespace) == (
        "ui", "https://brain.example.com/mcp", UI_KEY, "team/x",
    )
    # Non-secret fields left out start from the deployment's.
    assert cfg.tool_prefix == "gbrain_"
    raw = json.dumps(store.doc, default=str)
    assert UI_KEY not in raw and ENV_KEY not in raw
    assert store.doc["api_key"]["secret_enc"].startswith("kms1:")
    view = await integ.describe()
    assert view["source"] == "ui" and view["env_configured"] and view["api_key"] == "encrypted"
    assert UI_KEY not in json.dumps(view)

    await integ.delete()
    cfg = await integ.config()
    assert cfg.source == "env" and cfg.url == ENV_URL and cfg.api_key == ENV_KEY


@pytest.mark.asyncio
async def test_overriding_env_needs_key_reentered_or_cleared():
    integ, store = _integration(_settings(env=True))
    with pytest.raises(IntegrationConfigError, match="api key"):
        await integ.save({"write_namespace": "other"}, actor=None)
    assert store.doc is None
    await integ.save({"write_namespace": "other", "api_key": {}}, actor=None)
    cfg = await integ.config()
    assert cfg.source == "ui" and cfg.api_key == "" and cfg.url == ENV_URL


@pytest.mark.asyncio
async def test_ui_only_configuration_and_ciphertext_bound_to_host():
    integ, store = _integration()
    assert await integ.config() is None
    await integ.save({"url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}}, actor=None)
    assert (await integ.config()).api_key == UI_KEY
    with pytest.raises(IntegrationConfigError, match="re-enter"):
        await integ.save({"url": "https://other.example.com/mcp"}, actor=None)
    # A ciphertext moved to another host in the database does not decrypt.
    store.doc["url"] = "https://other.example.com/mcp"
    integ.invalidate()
    assert (await integ.status())["status"] == "unavailable"
    assert await integ.client() is None


@pytest.mark.asyncio
async def test_typed_key_refused_without_kms():
    integ, store = _integration(_settings(INTEGRATION_SECRET_KMS_KEY="", DATASOURCE_SECRET_KMS_KEY=""))
    with pytest.raises(IntegrationConfigError, match="KMS"):
        await integ.save({"url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}}, actor=None)
    assert store.doc is None


@pytest.mark.asyncio
async def test_secret_ref_needs_host_binding():
    integ, _ = _integration()
    with pytest.raises(IntegrationConfigError):
        await integ.save(
            {"url": "https://brain.example.com/mcp",
             "api_key": {"secret_ref": "projects/p/secrets/gbrain-key/versions/latest"}},
            actor=None,
        )


# ── URL rules ────────────────────────────────────────────────────────────────

@pytest.mark.parametrize("url", [
    f"http://{INTERNAL}:3131/mcp",
    "https://brain.example.com/mcp",
    "https://10.0.0.5/mcp",  # https: the egress guard decides at connect time
])
def test_allowed_urls(url):
    assert check_gbrain_url(url, [INTERNAL]) == url


@pytest.mark.parametrize("url,msg", [
    ("http://brain.example.com/mcp", "EGRESS_ALLOWED_INTERNAL_HOSTS"),
    ("http://10.0.0.5:3131/mcp", "EGRESS_ALLOWED_INTERNAL_HOSTS"),
    ("http://metadata.google.internal/computeMetadata", "metadata"),
    ("https://user:pw@brain.example.com/mcp", "credentials"),
    ("https://brain.example.com/mcp?key=x", "query"),
    ("ftp://brain.example.com/", "http"),
    ("", "required"),
])
def test_refused_urls(url, msg):
    with pytest.raises(IntegrationConfigError, match=msg):
        check_gbrain_url(url, [INTERNAL])


@pytest.mark.asyncio
async def test_stored_url_rechecked_against_current_allowlist():
    integ, store = _integration()
    await integ.save({"url": f"http://{INTERNAL}:3131/mcp", "api_key": {}}, actor=None)
    # The operator removes the host from the allowlist: the override stops
    # working instead of falling back to anything.
    integ._settings = _settings(EGRESS_ALLOWED_INTERNAL_HOSTS="")
    integ.invalidate()
    with pytest.raises(IntegrationSecretError, match="stored URL refused"):
        await integ.config()
    assert await integ.client() is None
    assert (await integ.status())["status"] == "unavailable"


@pytest.mark.asyncio
async def test_ui_client_is_egress_guarded_env_client_is_not():
    integ, _ = _integration()
    await integ.save({"url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}}, actor=None)
    client = await integ.client()
    assert isinstance(client, GbrainClient) and client._transport_factory is not None
    transport = client._transport_factory()
    try:
        assert isinstance(transport, GuardedMcpTransport)
    finally:
        await transport.aclose()
    env_integ, _ = _integration(_settings(env=True))
    env_client = await env_integ.client()
    assert env_client._transport_factory is None


# ── runtime reload ───────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_client_is_rebuilt_on_change_and_reused_otherwise():
    integ, _ = _integration(_settings(env=True), client_factory=_ok_status)
    first = await integ.client()
    assert first.cfg.source == "env" and await integ.client() is first
    await integ.save({"url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}}, actor=None)
    second = await integ.client()
    assert second is not first and second.cfg.url == "https://brain.example.com/mcp"
    await integ.delete()
    assert (await integ.client()).cfg.source == "env"


def _app(integ):
    get_settings.cache_clear()
    app = create_app()
    get_settings.cache_clear()
    app.state.container = SimpleNamespace(brain=integ, settings=get_settings())
    return app


@pytest.mark.asyncio
async def test_health_and_mcp_brain_follow_runtime_configuration(monkeypatch):
    monkeypatch.delenv("GBRAIN_URL", raising=False)
    integ, _ = _integration(client_factory=_ok_status)
    app = _app(integ)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as c:
        assert (await c.get("/health/brain")).json()["status"] == "not_configured"
        assert (await c.post("/mcp/brain", json={})).status_code == 404
        await integ.save({"url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}}, actor=None)
        assert (await c.get("/health/brain")).json() == {"status": "ok", "detail": None}
        # Mounted now: without a grant the gate refuses.
        assert (await c.post("/mcp/brain", json={})).status_code == 401
        await integ.delete()
        assert (await c.post("/mcp/brain", json={})).status_code == 404


@pytest.mark.asyncio
async def test_wrapper_404_while_unconfigured():
    calls = []

    async def inner(scope, receive, send):  # pragma: no cover — must not be reached
        calls.append(scope)

    async def off() -> bool:
        return False

    app = _BrainAuthWrapper(inner, "k", configured=off)
    sent = []

    async def send(msg):
        sent.append(msg)

    await app({"type": "http", "headers": []}, None, send)
    assert sent[0]["status"] == 404 and not calls


# ── settings API ─────────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_settings_api_round_trip_never_returns_key(monkeypatch):
    monkeypatch.delenv("GBRAIN_URL", raising=False)
    integ, store = _integration(client_factory=_ok_status)
    app = _app(integ)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as c:
        r = await c.put("/api/v1/integrations/gbrain", json={
            "url": "https://brain.example.com/mcp", "api_key": {"value": UI_KEY}, "timeout_seconds": 20,
        })
        assert r.status_code == 200, r.text
        assert UI_KEY not in r.text and r.json()["source"] == "ui"
        got = await c.get("/api/v1/integrations/gbrain")
        assert UI_KEY not in got.text and got.json()["timeout_seconds"] == 20
        bad = await c.put("/api/v1/integrations/gbrain", json={"url": "http://brain.example.com/mcp"})
        assert bad.status_code == 422 and "EGRESS_ALLOWED_INTERNAL_HOSTS" in bad.text
        assert (await c.delete("/api/v1/integrations/gbrain")).status_code == 204
    assert store.doc is None


@pytest.mark.asyncio
async def test_settings_need_super_admin():
    integ, store = _integration()
    container = SimpleNamespace(brain=integ, sentry=None)
    token = set_current_subject(Subject(id="u1", is_super_admin=False))
    try:
        for call in (
            routes.get_gbrain_settings(container),
            routes.put_gbrain_settings(routes.GbrainSettingsRequest(url="https://b.example.com/mcp"), container),
            routes.delete_gbrain_settings(container),
        ):
            with pytest.raises(HTTPException) as exc:
                await call
            assert exc.value.status_code == 403
    finally:
        from app.infrastructure.auth.authorization import _current_subject

        _current_subject.reset(token)
    assert store.doc is None


# ── agents get the effective configuration ──────────────────────────────────

def test_agent_entry_uses_effective_namespace_and_state():
    agent = AgentDefinition(id="w", name="W", default_runtime="k8s", brain_access="write")
    s = _settings(env=True, MCP_INTEGRATIONS="", AGENT_CALLBACK_URL="http://carrier.svc:8000")
    cfg = _build_agent_config(agent, s, run_id="r", workflow_id="wf", workflow_brain_access="write", brain_namespace="team/x")
    assert "`team/x/`" in cfg["system_prompt"]
    # "" means the effective configuration is off, whatever GBRAIN_URL says.
    off = _build_agent_config(agent, s, run_id="r", workflow_id="wf", workflow_brain_access="write", brain_namespace="")
    assert not any(m["name"] == "brain" for m in off["mcp_servers"])
    ui_only = _build_agent_config(agent, _settings(MCP_INTEGRATIONS="", AGENT_CALLBACK_URL="http://c:8000"),
                                  run_id="r", workflow_id="wf", workflow_brain_access="write", brain_namespace="carrier")
    assert any(m["name"] == "brain" for m in ui_only["mcp_servers"])


@pytest.mark.asyncio
async def test_effective_namespace_from_current_integration():
    from app.steps.agent_executor import _effective_brain_namespace

    integ, _ = _integration()
    previous = brain_integration.get_current()
    brain_integration.set_current(integ)
    try:
        assert await _effective_brain_namespace() == ""
        await integ.save({"url": "https://brain.example.com/mcp", "api_key": {}, "write_namespace": "kb"}, actor=None)
        assert await _effective_brain_namespace() == "kb"
    finally:
        brain_integration.set_current(previous)
