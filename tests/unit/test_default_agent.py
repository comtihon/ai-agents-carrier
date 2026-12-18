"""Carrier's built-in default agent (app.application.default_agent).

It is seeded at startup and kept as the code defines it, cannot be changed or
deleted through the API, and a dynamic step offers it to the dispatcher as the
lowest-priority agent, placed on the workflow owner's runtime.
"""
from __future__ import annotations

from types import SimpleNamespace
from typing import Any

import pytest
from httpx import ASGITransport, AsyncClient

from app.api.app import create_app
from app.application.default_agent import (
    DEFAULT_AGENT_ID,
    build_default_agent,
    ensure_default_agent,
    owner_runtime,
)
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.dynamic import DynamicConfig
from app.domain.models.runner import Runner
from app.domain.models.runtime_pool import PoolMember, RuntimePool
from tests.test_agents_api import InMemoryAgentBackend, _build_container


# ─── Seeding ────────────────────────────────────────────────────────────────


async def test_ensure_creates_the_builtin_agent_once():
    backend = InMemoryAgentBackend()
    await ensure_default_agent(backend)
    first = await backend.get(DEFAULT_AGENT_ID)
    assert first is not None and first.builtin
    assert first.visibility == "public" and first.owner_id is None
    assert first.default_runtime == "local"
    assert "model" not in first.agent_input  # provider and model agnostic

    stamp = first.updated_at
    await ensure_default_agent(backend)
    assert (await backend.get(DEFAULT_AGENT_ID)).updated_at == stamp  # unchanged: not rewritten


async def test_ensure_restores_a_changed_builtin_agent():
    backend = InMemoryAgentBackend()
    tampered = build_default_agent().model_copy(update={"agent_input": {"system_prompt": "x"}, "name": "Mine"})
    await backend.create(tampered)
    await ensure_default_agent(backend)
    restored = await backend.get(DEFAULT_AGENT_ID)
    assert restored.name == "Default agent"
    assert restored.agent_input == build_default_agent().agent_input


# ─── API ────────────────────────────────────────────────────────────────────


@pytest.fixture
async def api():
    backend = InMemoryAgentBackend()
    await backend.create(AgentDefinition(id="researcher", name="Researcher"))
    await ensure_default_agent(backend)
    app = create_app()
    app.state.container = _build_container(backend)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        yield c, backend


async def test_builtin_agent_is_listed_last_and_read_only(api):
    c, _ = api
    for view in ("full", "summary"):
        rows = (await c.get("/api/v1/agents", params={"view": view})).json()
        assert [r["id"] for r in rows] == ["researcher", DEFAULT_AGENT_ID]
        builtin = rows[-1]
        assert builtin["builtin"] is True
        assert builtin["can_edit"] is False
        assert builtin["can_share"] is False
        assert rows[0]["builtin"] is False


async def test_builtin_agent_cannot_be_changed_or_deleted(api):
    c, backend = api
    put = await c.put(f"/api/v1/agents/{DEFAULT_AGENT_ID}", json={"name": "Hijacked"})
    assert put.status_code == 403
    assert "built into carrier" in put.json()["detail"]
    addons = await c.put(f"/api/v1/agents/{DEFAULT_AGENT_ID}/addons", json={"addons": []})
    assert addons.status_code == 403
    delete = await c.delete(f"/api/v1/agents/{DEFAULT_AGENT_ID}")
    assert delete.status_code == 403
    assert (await backend.get(DEFAULT_AGENT_ID)).name == "Default agent"


async def test_an_agent_cannot_be_created_as_builtin(api):
    c, backend = api
    resp = await c.post("/api/v1/agents", json={"id": "sneaky", "builtin": True})
    assert resp.status_code == 201
    assert (await backend.get("sneaky")).builtin is False


# ─── Where it runs ──────────────────────────────────────────────────────────


class _Hub:
    def __init__(self, runners: list[Runner], online: set[str], pools: list[RuntimePool] | None = None) -> None:
        self.backend = SimpleNamespace(list_runners=self._list, get_runner=self._get)
        self._runners = {r.id: r for r in runners}
        self._online = online
        self.pool_backend = SimpleNamespace(list=self._pools) if pools is not None else None
        self._pool_list = pools or []

    async def _list(self) -> list[Runner]:
        return list(self._runners.values())

    async def _get(self, runner_id: str) -> Runner | None:
        return self._runners.get(runner_id)

    async def _pools(self) -> list[RuntimePool]:
        return self._pool_list

    def is_online(self, runner_id: str) -> bool:
        return runner_id in self._online

    async def active_limit(self, runner_id: str, agent: str) -> Any:
        return None


def _runner(rid: str, owner: str, *, default_agent: str | None = "claude", agents: list[str] | None = None) -> Runner:
    return Runner(id=rid, name=rid, owner_id=owner, visibility="private",
                  agents=agents if agents is not None else ["claude"], default_agent=default_agent)


async def test_owner_runtime_picks_the_owners_online_machine():
    hub = _Hub(
        [_runner("r-other", "bob"), _runner("r-off", "val"), _runner("r-on", "val", default_agent=None, agents=["codex"])],
        online={"r-other", "r-on"},
    )
    assert await owner_runtime("val", hub=hub) == {"kind": "runner", "runner_id": "r-on", "acp_agent": "codex"}


async def test_owner_runtime_is_carrier_without_an_online_machine():
    hub = _Hub([_runner("r-off", "val")], online=set())
    assert await owner_runtime("val", hub=hub) is None
    assert await owner_runtime(None, hub=hub) is None  # ownerless workflow (integration default)


async def test_owner_runtime_falls_back_to_the_owners_pool():
    agents = InMemoryAgentBackend()
    await agents.create(AgentDefinition(id="m1", default_runtime="runner", runner_id="r-team", protocol="acp"))
    pool = RuntimePool(id="p1", owner_id="val", visibility="private", members=[PoolMember(agent_id="m1")])
    hub = _Hub([_runner("r-team", "alice")], online={"r-team"}, pools=[pool])
    assert await owner_runtime("val", hub=hub, agent_backend=agents) == {"kind": "pool", "pool_id": "p1"}


# ─── Dispatcher ─────────────────────────────────────────────────────────────


def test_roster_lists_the_builtin_agent_last_as_lowest_priority():
    from app.infrastructure.orchestration.dynamic.dispatcher import build_roster

    config = DynamicConfig.model_validate({"agent_pool": [{"agent_id": DEFAULT_AGENT_ID}, {"agent_id": "coder"}]})
    roster = build_roster(config, {
        DEFAULT_AGENT_ID: build_default_agent(),
        "coder": AgentDefinition(id="coder", name="Coder", description="writes code"),
    })
    lines = [line for line in roster.splitlines() if line.startswith("- agent_id")]
    assert lines[0].startswith("- agent_id: coder")
    assert "LOWEST PRIORITY" in lines[1] and DEFAULT_AGENT_ID in lines[1]
    assert "LOWEST PRIORITY" not in lines[0]


def test_empty_pool_is_valid_with_the_default_agent():
    from app.infrastructure.orchestration.dynamic.node import validate_dynamic_steps

    assert validate_dynamic_steps([{"id": "a", "type": "dynamic", "agent_pool": []}]) == []
    assert DynamicConfig.model_validate({}).default_agent is True


class _Runner:
    def __init__(self, backend: InMemoryAgentBackend, owner_id: str | None) -> None:
        self._agent_backend = backend
        self.owner_id = owner_id
        self.id = "wf-1"


async def test_dynamic_step_offers_the_default_agent_on_the_owners_runtime(monkeypatch):
    from app.infrastructure.orchestration.dynamic import node

    backend = InMemoryAgentBackend()
    await ensure_default_agent(backend)
    hub = _Hub([_runner("r-on", "val")], online={"r-on"})
    monkeypatch.setattr("app.application.runners.get_runner_hub", lambda: hub)

    config = DynamicConfig.model_validate({"agent_pool": []})
    offered = await node._offer_default_agent(_Runner(backend, "val"), config)
    assert offered is not None
    agent_id, agent_def = offered
    assert agent_id == DEFAULT_AGENT_ID
    entry = config.pool_entry(DEFAULT_AGENT_ID)
    assert entry is not None and entry.runtime == {"kind": "runner", "runner_id": "r-on", "acp_agent": "claude"}
    # As this workflow uses it: on the owner's machine over ACP.
    assert agent_def.default_runtime == "runner" and agent_def.runner_id == "r-on" and agent_def.protocol == "acp"


async def test_dynamic_step_runs_the_default_agent_in_carrier_without_an_owner_runtime(monkeypatch):
    from app.infrastructure.orchestration.dynamic import node

    backend = InMemoryAgentBackend()
    await ensure_default_agent(backend)
    monkeypatch.setattr("app.application.runners.get_runner_hub", lambda: _Hub([], online=set()))

    config = DynamicConfig.model_validate({"agent_pool": []})
    _, agent_def = await node._offer_default_agent(_Runner(backend, None), config)
    assert config.pool_entry(DEFAULT_AGENT_ID).runtime is None
    assert agent_def.default_runtime == "local"


async def test_dynamic_step_respects_opt_out_and_an_authored_entry(monkeypatch):
    from app.infrastructure.orchestration.dynamic import node

    backend = InMemoryAgentBackend()
    await ensure_default_agent(backend)
    monkeypatch.setattr("app.application.runners.get_runner_hub", lambda: _Hub([], online=set()))

    off = DynamicConfig.model_validate({"agent_pool": [{"agent_id": "coder"}], "default_agent": False})
    assert await node._offer_default_agent(_Runner(backend, "val"), off) is None
    assert off.pool_entry(DEFAULT_AGENT_ID) is None

    listed = DynamicConfig.model_validate({"agent_pool": [{"agent_id": DEFAULT_AGENT_ID, "max_instances": 5}]})
    assert await node._offer_default_agent(_Runner(backend, "val"), listed) is None
    assert listed.pool_entry(DEFAULT_AGENT_ID).max_instances == 5
