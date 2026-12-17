"""LLM integrations with ``auth: google_adc`` (Vertex AI, no API key)."""
from __future__ import annotations

import datetime
import json

import httpx
import pytest

import app.core.config as cfg
from app.api import broker
from app.core.config import LLMIntegrationConfig, Settings
from app.infrastructure.auth import agent_grant as ag
from app.infrastructure.auth import google_adc_token as gat
from app.infrastructure.auth.google_adc_token import GoogleAdcAuth, GoogleAdcError, GoogleAdcTokenSource

HMAC = "test-grant-key-0123456789abcdef-0123456789"
VERTEX_URL = "https://aiplatform.eu.rep.googleapis.com/v1/projects/p/locations/eu/endpoints/openapi"
LLM = json.dumps([
    {"name": "vertex", "base_url": VERTEX_URL, "default_model": "google/gemini-4-neon",
     "auth": "google_adc", "allowed_models": ["google/gemini-*"]},
])


class _FakeCreds:
    """google-auth-shaped credential: refresh() issues tok-1, tok-2, ..."""

    def __init__(self, ttl_s: float = 3600.0) -> None:
        self.refreshes = 0
        self.ttl_s = ttl_s
        self.token: str | None = None
        self.expiry: datetime.datetime | None = None

    def refresh(self, _request) -> None:
        self.refreshes += 1
        self.token = f"ya29.tok-{self.refreshes}"
        self.expiry = datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None) + datetime.timedelta(
            seconds=self.ttl_s
        )


@pytest.fixture(autouse=True)
def _fresh(monkeypatch):
    monkeypatch.delenv("VERTEX_API_KEY", raising=False)
    monkeypatch.setattr(gat, "_refresh", lambda creds: creds.refresh(None))
    gat.reset_google_adc_token_sources()
    ag.set_revocations(ag.GrantRevocations())
    yield
    gat.reset_google_adc_token_sources()


def _install(monkeypatch, creds) -> GoogleAdcTokenSource:
    src = GoogleAdcTokenSource(credentials=creds)
    monkeypatch.setattr(gat, "get_google_adc_token_source", lambda *a, **k: src)
    return src


def _settings(**kw) -> Settings:
    base = dict(
        LLM_INTEGRATIONS=LLM, BASE_URL="https://carrier.example", AGENT_CALLBACK_URL="http://carrier.svc:8000",
        MCP_BROKER_ENABLED="true", AGENT_GRANT_SIGNING_KEY=HMAC,
    )
    base.update(kw)
    return Settings(**base)


# ── token source ─────────────────────────────────────────────────────────

def test_token_is_cached_until_near_expiry():
    creds = _FakeCreds(ttl_s=3600)
    src = GoogleAdcTokenSource(credentials=creds)
    assert src.token() == "ya29.tok-1"
    assert src.token() == "ya29.tok-1"
    assert creds.refreshes == 1


def test_token_refreshes_inside_the_buffer():
    creds = _FakeCreds(ttl_s=60)  # less than the 5 min refresh buffer
    src = GoogleAdcTokenSource(credentials=creds)
    assert src.token() == "ya29.tok-1"
    assert src.token() == "ya29.tok-2"


async def test_async_token_and_masking():
    from app.infrastructure.net.secret_mask import get_secret_masker

    src = GoogleAdcTokenSource(credentials=_FakeCreds())
    tok = await src.atoken()
    assert tok == "ya29.tok-1"
    assert tok not in get_secret_masker().mask(f"leak {tok}")


def test_missing_adc_raises_without_detail(monkeypatch):
    def boom(_scopes):
        raise RuntimeError("secret-ish detail")

    monkeypatch.setattr(gat, "_default_credentials", boom)
    with pytest.raises(GoogleAdcError) as exc:
        GoogleAdcTokenSource().token()
    assert "secret-ish" not in str(exc.value)


# ── httpx auth hook ──────────────────────────────────────────────────────

async def test_auth_sets_a_current_token_per_request():
    creds = _FakeCreds(ttl_s=60)  # every call refreshes → a new token each time
    src = GoogleAdcTokenSource(credentials=creds)
    seen: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request.headers["authorization"])
        return httpx.Response(200)

    async with httpx.AsyncClient(auth=GoogleAdcAuth(src), transport=httpx.MockTransport(handler)) as c:
        await c.get("https://x.example/a", headers={"Authorization": "Bearer placeholder"})
        await c.get("https://x.example/b")
    with httpx.Client(auth=GoogleAdcAuth(src), transport=httpx.MockTransport(handler)) as c:
        c.get("https://x.example/c")
    assert seen == ["Bearer ya29.tok-1", "Bearer ya29.tok-2", "Bearer ya29.tok-3"]


# ── config ───────────────────────────────────────────────────────────────

def test_google_adc_is_configured_without_key(monkeypatch):
    s = _settings(LLM_INTEGRATIONS=json.dumps([
        {"name": "vertex", "base_url": VERTEX_URL, "default_model": "m", "auth": "google_adc"},
        {"name": "keyless", "base_url": "https://k.example/v1", "default_model": "m"},
    ]))
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    vertex, keyless = s.get_llm_integrations()
    assert vertex.uses_google_adc() and vertex.is_configured()
    assert vertex.resolved_api_style() == "openai"
    assert not keyless.uses_google_adc() and not keyless.is_configured()
    assert LLMIntegrationConfig(name="a", base_url="u", default_model="m").auth == "api_key"


async def test_providers_route_reports_configured(monkeypatch):
    from app.api.routes.llm import list_providers

    s = _settings()
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    resp = await list_providers(s)
    assert resp.providers[0].configured is True and resp.providers[0].auth == "google_adc"


# ── LLM client (workflow / meta LLM) ─────────────────────────────────────

async def test_build_llm_sends_fresh_adc_token(monkeypatch):
    from app.core.container import build_llm_native

    creds = _FakeCreds(ttl_s=60)
    _install(monkeypatch, creds)
    s = _settings(META_LLM_PROVIDER="vertex", META_LLM_MODEL="google/gemini-4-neon")
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    seen: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(200, json={
            "id": "c1", "object": "chat.completion", "created": 0, "model": "google/gemini-4-neon",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}],
        })

    llm = build_llm_native(s.meta_llm_provider, s.meta_llm_model, s)
    assert isinstance(llm.http_async_client.auth, GoogleAdcAuth)
    llm.http_async_client._transport = httpx.MockTransport(handler)
    llm.http_client._transport = httpx.MockTransport(handler)
    assert (await llm.ainvoke("hi")).content == "ok"
    assert (await llm.ainvoke("hi")).content == "ok"
    assert llm.invoke("hi").content == "ok"
    assert [r.headers["authorization"] for r in seen] == [
        "Bearer ya29.tok-1", "Bearer ya29.tok-2", "Bearer ya29.tok-3",
    ]
    assert str(seen[0].url) == f"{VERTEX_URL}/chat/completions"
    assert json.loads(seen[0].content)["model"] == "google/gemini-4-neon"


# ── broker LLM proxy + agent config ──────────────────────────────────────

async def test_llm_proxy_uses_adc_bearer(monkeypatch):
    from starlette.applications import Starlette
    from starlette.routing import Route

    _install(monkeypatch, _FakeCreds())
    s = _settings()
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    monkeypatch.setattr(broker, "get_settings", lambda: s)
    upstream: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        upstream.append(request)
        return httpx.Response(200, json={"id": "c", "choices": []})

    real_client = httpx.AsyncClient
    monkeypatch.setattr(broker.httpx, "AsyncClient", lambda **kw: real_client(transport=httpx.MockTransport(handler)))
    app = Starlette(routes=[Route("/llm-proxy/{provider}/{path:path}", broker.llm_proxy, methods=["POST"])])
    tok = await ag.mint_agent_grant(ag.AgentGrant(run_id="r", llm={"vertex": ["google/gemini-*"]}), s)
    async with real_client(transport=httpx.ASGITransport(app=app), base_url="http://carrier") as c:
        r = await c.post("/llm-proxy/vertex/chat/completions", headers={"authorization": f"Bearer {tok}"},
                         json={"model": "google/gemini-4-neon", "messages": []})
        assert r.status_code == 200
        r = await c.post("/llm-proxy/vertex/chat/completions", headers={"authorization": f"Bearer {tok}"},
                         json={"model": "gpt-4o", "messages": []})
        assert r.status_code == 403
    assert len(upstream) == 1
    assert str(upstream[0].url) == f"{VERTEX_URL}/chat/completions"
    assert upstream[0].headers["authorization"] == "Bearer ya29.tok-1"
    assert tok not in json.dumps(dict(upstream[0].headers))


async def test_llm_proxy_503_when_adc_unavailable(monkeypatch):
    from starlette.applications import Starlette
    from starlette.routing import Route

    def boom(_scopes):
        raise RuntimeError("no metadata server")

    monkeypatch.setattr(gat, "_default_credentials", boom)
    s = _settings()
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    monkeypatch.setattr(broker, "get_settings", lambda: s)
    app = Starlette(routes=[Route("/llm-proxy/{provider}/{path:path}", broker.llm_proxy, methods=["POST"])])
    tok = await ag.mint_agent_grant(ag.AgentGrant(run_id="r", llm={"vertex": ["*"]}), s)
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://carrier") as c:
        r = await c.post("/llm-proxy/vertex/chat/completions", headers={"authorization": f"Bearer {tok}"},
                         json={"model": "google/gemini-4-neon"})
    assert r.status_code == 503


def test_agent_config_brokers_adc_provider_and_forwards_nothing_without_broker(monkeypatch):
    from app.application.agent_broker import GRANT_PLACEHOLDER
    from app.domain.models.agent_definition import AgentDefinition
    from app.steps.agent_executor import _build_agent_config

    agent = AgentDefinition(id="dev", name="Dev", default_runtime="k8s")
    s = _settings()
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(agent, s, run_id="run-1")
    assert conf["_broker"]["llm"] == {"vertex": ["google/gemini-*"]}
    assert conf["credentials"]["VERTEX_API_KEY"] == GRANT_PLACEHOLDER
    assert conf["credentials"]["VERTEX_BASE_URL"].endswith("/llm-proxy/vertex")

    s = _settings(MCP_BROKER_ENABLED="false")
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    conf = _build_agent_config(agent, s, run_id="run-1")
    assert "VERTEX_API_KEY" not in conf["credentials"]
