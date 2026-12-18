"""REST surface of definition repositories (docs/definition-repos.md)."""

from __future__ import annotations

import hashlib
import hmac

import pytest
from fastapi import HTTPException
from httpx import ASGITransport, AsyncClient

from app.api.app import create_app
from app.api.routes.definition_repos import _require_super_admin
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.definition_repo import DefinitionRepo, ItemSource
from app.infrastructure.auth.authorization import Subject, reset_current_subject, set_current_subject
from app.infrastructure.persistence.definition_repo_backend import InMemoryDefinitionRepoBackend
from tests.test_agents_api import InMemoryAgentBackend, _build_container

SOURCE = ItemSource(repo_id="market", repo_name="Market", path="agents/reviewer.yaml", commit="c" * 40,
                    mode="read_only", blob="b" * 40)


@pytest.fixture
async def client(monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setenv("WEBHOOK_SECRET", "unit-test-webhook-secret")
    from app.core.config import get_settings

    get_settings.cache_clear()
    agents = InMemoryAgentBackend()
    await agents.create(AgentDefinition(id="reviewer", name="Reviewer", source=SOURCE))
    container = _build_container(agents)
    repos = InMemoryDefinitionRepoBackend()
    await repos.create(DefinitionRepo(id="market", name="Market", url="https://github.com/o/market.git"))
    container.definition_repo_backend = repos
    app = create_app()
    app.state.container = container
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        yield c, agents, repos, container
    get_settings.cache_clear()


async def test_read_only_agent_cannot_be_changed_or_deleted(client) -> None:
    c, agents, _, _ = client
    resp = await c.put("/api/v1/agents/reviewer", json={"name": "Renamed"})
    assert resp.status_code == 403 and "read-only" in resp.json()["detail"]
    assert (await c.delete("/api/v1/agents/reviewer")).status_code == 403
    assert (await agents.get("reviewer")).name == "Reviewer"


async def test_agent_summary_carries_its_source(client) -> None:
    c, *_ = client
    agents = (await c.get("/api/v1/agents?view=summary")).json()
    entry = next(a for a in (agents if isinstance(agents, list) else agents["agents"]) if a["id"] == "reviewer")
    assert entry["source"]["repo_id"] == "market"


async def test_repo_api_never_returns_secrets(client) -> None:
    c, *_ = client
    resp = await c.post("/api/v1/definition-repos", json={
        "id": "second", "url": "https://github.com/o/second.git", "enabled": False,
    })
    assert resp.status_code == 201, resp.text
    body = resp.json()
    assert body["webhook_secret"] and body["webhook_url"] == "/api/v1/webhooks/definition-repos/second"
    listed = (await c.get("/api/v1/definition-repos")).text
    assert body["webhook_secret"] not in listed and "derived" not in listed
    assert (await c.post("/api/v1/definition-repos", json={"id": "second", "url": "https://github.com/o/x.git",
                                                           "enabled": False})).status_code == 409
    bad = await c.post("/api/v1/definition-repos", json={"id": "x", "url": "file:///etc"})
    assert bad.status_code == 422


async def test_webhook_needs_the_signature(client) -> None:
    c, *_ = client
    secret = (await c.post("/api/v1/definition-repos", json={
        "id": "hooked", "url": "https://github.com/o/h.git", "enabled": False,
    })).json()["webhook_secret"]
    body = b"{}"
    assert (await c.post("/api/v1/webhooks/definition-repos/hooked", content=body)).status_code == 401
    assert (await c.post("/api/v1/webhooks/definition-repos/nope", content=body)).status_code == 401
    sig = "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
    ok = await c.post("/api/v1/webhooks/definition-repos/hooked", content=body,
                      headers={"X-Hub-Signature-256": sig})
    assert ok.status_code == 202 and ok.json() == {"accepted": True, "sync": False}  # disabled: no sync


def test_only_super_admins() -> None:
    token = set_current_subject(Subject(id="u1", name="User", is_super_admin=False))
    try:
        with pytest.raises(HTTPException) as err:
            _require_super_admin()
        assert err.value.status_code == 403
    finally:
        reset_current_subject(token)
    token = set_current_subject(Subject(id="u2", name="Admin", is_super_admin=True))
    try:
        assert _require_super_admin().id == "u2"
    finally:
        reset_current_subject(token)
