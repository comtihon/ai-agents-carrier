"""Agent callback routes check a per-step grant and the caller's identity."""
from __future__ import annotations

import json
import logging
import time

import pytest
from httpx import ASGITransport, AsyncClient
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage
from unittest.mock import AsyncMock, MagicMock

import app.core.config as config_module
from app.api.app import create_app
from app.application.agent_broker import attach_callback_grant
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.graph_run import GraphRun
from app.infrastructure.auth import agent_identity as ai
from app.infrastructure.auth.agent_grant import GrantRevocations, get_revocations, set_revocations
from app.infrastructure.auth.brain_grant import BrainGrant, mint_brain_grant
from app.infrastructure.auth.callback_grant import (
    CallbackGrant,
    mint_callback_grant,
    verify_callback_grant,
)
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.tools.mcp_client import McpToolsProvider

KEY = "callback-signing-key-0123456789abcdef"


def _settings(**kw) -> Settings:
    return Settings(CALLBACK_GRANT_SIGNING_KEY=KEY, **kw)


@pytest.fixture(autouse=True)
def _fresh_state(monkeypatch):
    previous = get_revocations()
    set_revocations(GrantRevocations())
    monkeypatch.setattr(config_module, "get_settings", lambda: _settings())
    yield
    set_revocations(previous)
    ai.set_pod_verifier(None)


def _use(monkeypatch, **kw) -> None:
    monkeypatch.setattr(config_module, "get_settings", lambda: _settings(**kw))


def _run(run_id: str = "run-1", step: str = "step1") -> GraphRun:
    return GraphRun(id=run_id, graph_id="g", user_request="x", status="running", current_step=step, state={})


def _container(run: GraphRun) -> ApplicationContainer:
    repo = AsyncMock(spec=MongoGraphRunRepository)
    repo.get = AsyncMock(return_value=run)
    repo.update = AsyncMock()
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    mongo = MagicMock()
    mongo.close = AsyncMock()
    return ApplicationContainer(
        settings=Settings(), llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp, yaml_graph_registry=YamlGraphRegistry({}), mongo_provider=mongo,
        run_repository=repo, openhands=MagicMock(spec=OpenHandsAdapter),
    )


async def _progress(run: GraphRun, token: str | None = None, **headers) -> int:
    app = create_app()
    app.state.container = _container(run)
    if token:
        headers["Authorization"] = f"Bearer {token}"
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        resp = await c.post(f"/api/v1/runs/{run.id}/agent/progress", json={"message": "hi"}, headers=headers)
    return resp.status_code


def _grant(**kw) -> str:
    base = {"run_id": "run-1", "step_id": "step1", "scope": "run-1_step1_0"}
    return mint_callback_grant(CallbackGrant(**{**base, **kw}), KEY)


# ── token ─────────────────────────────────────────────────────────────────


def test_round_trip_and_expiry():
    token = _grant()
    grant = verify_callback_grant(token, KEY)
    assert grant is not None and grant.run_id == "run-1" and "output" in grant.kinds
    assert verify_callback_grant(token, "another-key-0123456789abcdef") is None
    assert verify_callback_grant(token, KEY, now=time.time() + 2 * 86400) is None


def test_other_grant_kinds_are_not_callback_grants():
    brain = mint_brain_grant(BrainGrant(run_id="run-1"), KEY)
    assert verify_callback_grant(brain, KEY) is None


def test_attach_callback_grant():
    cnf = {"kind": "pod", "namespace": "agents", "release": "agent-a-run1"}
    cfg = attach_callback_grant({"model": "m"}, settings=_settings(), run_id="run-1", step_id="s",
                                scope="run-1_s_0", agent_id="a", cnf=cnf)
    grant = verify_callback_grant(cfg["callback_grant"], KEY)
    assert grant.cnf == cnf and grant.scope == "run-1_s_0" and grant.agent_id == "a"
    assert attach_callback_grant({"model": "m"}, settings=Settings(), run_id="r", step_id="s",
                                 scope="x", agent_id="a", cnf=None) == {"model": "m"}


# ── routes ────────────────────────────────────────────────────────────────


async def test_valid_grant_accepted_and_audited(caplog):
    caplog.set_level(logging.INFO, logger="app.api.routes.agent_callbacks")
    assert await _progress(_run(), _grant()) == 202
    line = next(r.getMessage() for r in caplog.records if r.getMessage().startswith("callback_audit "))
    record = json.loads(line.split(" ", 1)[1])
    assert record["auth"] == "grant" and record["outcome"] == "ok" and record["identity"] == "unverified"


async def test_no_grant_passes_in_rollout(caplog):
    caplog.set_level(logging.INFO, logger="app.api.routes.agent_callbacks")
    assert await _progress(_run()) == 202
    assert any('"auth": "run_id-only"' in r.getMessage() for r in caplog.records)


async def test_unrelated_authorization_is_treated_as_no_grant():
    assert await _progress(_run(), "some-user-jwt") == 202


@pytest.mark.parametrize("token", [
    "cbg1.e30.bad",
    "wrong-run",
    "wrong-kind",
    "expired",
])
async def test_invalid_grant_rejected(token):
    tokens = {
        "wrong-run": _grant(run_id="run-2"),
        "wrong-kind": _grant(kinds=["output"]),
        "expired": mint_callback_grant(CallbackGrant(run_id="run-1", expires_at=int(time.time()) - 5), KEY),
    }
    assert await _progress(_run(), tokens.get(token, token)) == 401


async def test_grant_required(monkeypatch):
    _use(monkeypatch, AGENT_CALLBACK_GRANT_REQUIRED="true")
    assert await _progress(_run()) == 401
    assert await _progress(_run(), _grant()) == 202


async def test_identity_required_implies_grant(monkeypatch):
    _use(monkeypatch, AGENT_IDENTITY_REQUIRED="true")
    assert await _progress(_run()) == 401


async def test_no_downgrade_after_a_grant_was_seen():
    run = _run()
    assert await _progress(run, _grant()) == 202
    assert await _progress(run) == 401
    # Another step of the same run, whose agent never had a grant, still works.
    assert await _progress(_run(step="step2")) == 202


class _FakeK8s:
    def token_review(self, token, audience):
        return {"authenticated": True, "audiences": [audience],
                "username": "system:serviceaccount:agents:default",
                "extra": {"authentication.kubernetes.io/pod-name": ["agent-a-run1-0"],
                          "authentication.kubernetes.io/pod-uid": ["uid-1"]}}

    def read_pod(self, namespace, name):
        return {"uid": "uid-1", "labels": {ai.RELEASE_LABEL: "agent-a-run1"}, "phase": "Running",
                "image_ids": ["ghcr.io/x/agent@sha256:good"]}


async def test_pod_bound_grant_needs_pod_token_when_required(monkeypatch):
    ai.set_pod_verifier(ai.PodIdentityVerifier(_FakeK8s()))
    _use(monkeypatch, AGENT_IDENTITY_REQUIRED="true")
    token = _grant(cnf={"kind": "pod", "namespace": "agents", "release": "agent-a-run1"})
    assert await _progress(_run(), token) == 403
    assert await _progress(_run(), token, **{ai.POD_TOKEN_HEADER: "pod-token"}) == 202


async def test_presented_identity_is_checked_in_rollout(monkeypatch):
    class _Refusing(_FakeK8s):
        def token_review(self, token, audience):
            return {"authenticated": False}

    ai.set_pod_verifier(ai.PodIdentityVerifier(_Refusing()))
    token = _grant(cnf={"kind": "pod", "namespace": "agents", "release": "agent-a-run1"})
    assert await _progress(_run(), token) == 202  # no token presented: rollout
    assert await _progress(_run(), token, **{ai.POD_TOKEN_HEADER: "forged"}) == 403


# ── client ────────────────────────────────────────────────────────────────


def test_backend_client_headers(tmp_path, monkeypatch):
    import pathlib
    import sys

    monkeypatch.syspath_prepend(str(pathlib.Path(__file__).resolve().parents[1] / "client"))
    sys.modules.pop("agent_server", None)
    from agent_server.backend_client import BackendClient

    token_file = tmp_path / "token"
    token_file.write_text("pod-token\n")
    c = BackendClient("http://b", "run-1", callback_grant="cbg1.x.y", agent_token_file=str(token_file))
    assert c._headers() == {"Authorization": "Bearer cbg1.x.y", "X-Carrier-Agent-Token": "pod-token"}
    assert BackendClient("http://b", "run-1", agent_token_file=str(token_file))._headers() == {}
    missing = BackendClient("http://b", "run-1", callback_grant="g", agent_token_file=str(tmp_path / "no"))
    assert missing._headers() == {"Authorization": "Bearer g"}
