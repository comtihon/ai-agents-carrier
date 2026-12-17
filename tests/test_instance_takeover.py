"""Instance takeover: the newest carrier process serves, older ones hand over.

Several ``InstanceTakeover``s share one in-memory backend, standing in for
several processes sharing the MongoDB document. Time is a fake clock that
every ``sleep`` advances, so the tests run instantly.
"""
from __future__ import annotations

import asyncio
import logging
from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, MagicMock

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.application import instance_takeover as takeover_module
from app.application.instance_takeover import InstanceTakeover, TrafficSignal, get_traffic_signal
from app.application.runners import CLOSE_SUPERSEDED, RunnerHub, RunnerOffline, RunnerSession
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.instance_generation import InstanceIdentity
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.instance_generation_backend import InMemoryInstanceGenerationBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider

T0 = datetime(2026, 12, 17, 10, 0, tzinfo=timezone.utc)


@pytest.fixture(autouse=True)
def _fresh_traffic_signal(monkeypatch):
    """The traffic signal is process-wide: each test starts without traffic."""
    monkeypatch.setattr(takeover_module, "_traffic_signal", TrafficSignal())


class Clock:
    def __init__(self) -> None:
        self.now = T0

    def __call__(self) -> datetime:
        return self.now

    async def sleep(self, seconds: float) -> None:
        self.now += timedelta(seconds=seconds)
        await asyncio.sleep(0)


def _identity(name: str, revision: str = "") -> InstanceIdentity:
    return InstanceIdentity(instance_id=name, revision=revision, host="h", started_at=T0)


def _takeover(backend, clock: Clock, events: list, name: str, revision: str = "", **kw) -> InstanceTakeover:
    async def on_active() -> None:
        events.append((name, "active"))

    async def on_yield() -> None:
        events.append((name, "yield"))

    kw.setdefault("claim_delay_s", 0)
    return InstanceTakeover(
        backend, _identity(name, revision),
        on_active=on_active, on_yield=on_yield,
        exit=lambda: events.append((name, "exit")),
        clock=clock, sleep=clock.sleep, **kw,
    )


async def _until(predicate, turns: int = 2000) -> None:
    for _ in range(turns):
        if predicate():
            return
        await asyncio.sleep(0)
    raise AssertionError("condition not reached")


async def _cancel(*tasks: asyncio.Task) -> None:
    for t in tasks:
        t.cancel()
    await asyncio.gather(*tasks, return_exceptions=True)


async def test_first_instance_claims_and_activates_without_waiting():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    a = _takeover(backend, clock, events, "a", "rev-1")
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    assert a.generation == 1
    assert events == [("a", "active")]
    state = await backend.read()
    assert state.holder.instance_id == "a" and [g.generation for g in state.live] == [1]
    await _cancel(task)


async def test_new_instance_takes_over_and_old_one_yields_first(caplog):
    caplog.set_level(logging.INFO, logger="app.application.instance_takeover")
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    old = _takeover(backend, clock, events, "old", "rev-1")
    old_task = asyncio.create_task(old.run())
    await _until(lambda: old.state == "active")

    new = _takeover(backend, clock, events, "new", "rev-2")
    new_task = asyncio.create_task(new.run())
    await _until(lambda: new.state == "active")

    # The old process handed over (and exited) before the new one started its
    # recovery and schedulers.
    assert events == [("old", "active"), ("old", "yield"), ("old", "exit"), ("new", "active")]
    assert old.state == "yielded" and old_task.done()
    state = await backend.read()
    assert state.generation == 2 and state.holder.instance_id == "new"
    assert [g.generation for g in state.live] == [2]
    claim = [r for r in caplog.records if "claimed generation 2" in r.getMessage()]
    assert claim and claim[0].levelno == logging.INFO
    yielded = [r for r in caplog.records if "superseded by generation 2" in r.getMessage()]
    assert yielded and yielded[0].levelno == logging.WARNING and "rev-1" in yielded[0].getMessage()

    # A yielded process never claims again.
    for _ in range(50):
        await clock.sleep(5)
    assert (await backend.read()).generation == 2
    await _cancel(new_task)


async def test_two_instances_starting_at_once_resolve_to_the_later_claim():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    old = _takeover(backend, clock, events, "old")
    old_task = asyncio.create_task(old.run())
    await _until(lambda: old.state == "active")
    b = _takeover(backend, clock, events, "b")
    c = _takeover(backend, clock, events, "c")
    tasks = [asyncio.create_task(b.run()), asyncio.create_task(c.run())]
    await _until(lambda: c.state == "active")
    await _until(lambda: b.state == "yielded")
    assert (b.generation, c.generation) == (2, 3)
    assert ("b", "active") not in events
    assert {("old", "exit"), ("b", "exit")} <= set(events)
    assert [g.generation for g in (await backend.read()).live] == [3]
    await _cancel(old_task, *tasks)


async def test_waits_for_a_live_predecessor_until_the_timeout(caplog):
    caplog.set_level(logging.WARNING, logger="app.application.instance_takeover")
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    # A predecessor that keeps a fresh heartbeat but never looks at the document.
    await backend.claim(_identity("stuck"), T0)
    new = _takeover(backend, clock, events, "new", heartbeat_s=100, handover_timeout_s=60)
    task = asyncio.create_task(new.run())

    async def keep_alive() -> None:
        while True:
            await backend.heartbeat(1, _identity("stuck"), clock.now)
            await asyncio.sleep(0)

    beat = asyncio.create_task(keep_alive())
    await _until(lambda: new.state == "active")
    assert clock.now - T0 >= timedelta(seconds=60)
    assert any("did not hand over within 60s" in r.getMessage() for r in caplog.records)
    assert [g.generation for g in (await backend.read()).live] == [2]
    await _cancel(task, beat)


async def test_dead_predecessor_is_not_waited_for():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    await backend.claim(_identity("crashed"), T0 - timedelta(minutes=10))
    new = _takeover(backend, clock, events, "new")
    activated: list[datetime] = []
    new._on_active = AsyncMock(side_effect=lambda: activated.append(clock.now))
    task = asyncio.create_task(new.run())
    await _until(lambda: new.state == "active")
    assert activated == [T0]
    assert [g.generation for g in (await backend.read()).live] == [2]
    await _cancel(task)


async def test_heartbeat_keeps_the_active_instance_live():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    a = _takeover(backend, clock, events, "a", poll_s=5, heartbeat_s=15)
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    await _until(lambda: clock.now - T0 >= timedelta(seconds=120))
    [live] = (await backend.read()).live
    assert clock.now - live.heartbeat_at <= timedelta(seconds=20)
    await _cancel(task)


async def test_stop_releases_the_generation_for_a_successor():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    a = _takeover(backend, clock, events, "a")
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    await _cancel(task)
    await a.stop()
    assert (await backend.read()).live == []
    assert ("a", "exit") not in events


# ── MongoDB failures ────────────────────────────────────────────────────────


class FlakyBackend(InMemoryInstanceGenerationBackend):
    """Raises on the named operations while ``failing`` holds them."""

    def __init__(self) -> None:
        super().__init__()
        self.failing: set[str] = set()
        self.calls: dict[str, int] = {}

    def _maybe_fail(self, op: str) -> None:
        self.calls[op] = self.calls.get(op, 0) + 1
        if op in self.failing:
            raise ConnectionError(f"mongo down ({op})")

    async def read(self):
        self._maybe_fail("read")
        return await super().read()

    async def claim(self, identity, now):
        self._maybe_fail("claim")
        return await super().claim(identity, now)

    async def heartbeat(self, generation, identity, now):
        self._maybe_fail("heartbeat")
        return await super().heartbeat(generation, identity, now)


async def test_claim_is_retried_while_mongo_fails():
    backend, clock, events = FlakyBackend(), Clock(), []
    backend.failing = {"claim"}
    a = _takeover(backend, clock, events, "a")
    task = asyncio.create_task(a.run())
    await _until(lambda: backend.calls.get("claim", 0) >= 3)
    assert a.state == "starting" and a.generation is None
    backend.failing = set()
    await _until(lambda: a.state == "active")
    assert a.generation == 1
    await _cancel(task)


async def test_handover_wait_with_mongo_down_proceeds_after_the_timeout_and_never_yields():
    backend, clock, events = FlakyBackend(), Clock(), []
    await backend.claim(_identity("old"), T0)  # alive predecessor
    a = _takeover(backend, clock, events, "a", handover_timeout_s=60)
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "waiting")
    backend.failing = {"read"}
    await backend.claim(_identity("newer"), clock.now)  # a newer generation it cannot see
    started = clock.now
    await _until(lambda: a.state == "active")
    assert clock.now - started >= timedelta(seconds=55)
    assert events == [("a", "active")]
    await _cancel(task)


async def test_watch_survives_read_and_heartbeat_failures_without_yielding():
    backend, clock, events = FlakyBackend(), Clock(), []
    a = _takeover(backend, clock, events, "a", poll_s=5, heartbeat_s=15)
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    backend.failing = {"read", "heartbeat"}
    await backend.claim(_identity("newer"), clock.now)
    reads = backend.calls["read"]
    await _until(lambda: backend.calls["read"] >= reads + 20 and backend.calls.get("heartbeat", 0) >= 3)
    assert a.state == "active" and ("a", "exit") not in events
    # Once Mongo answers again, the newer generation is seen and honoured.
    backend.failing = set()
    await _until(lambda: a.state == "yielded")
    assert events[-2:] == [("a", "yield"), ("a", "exit")]
    await _cancel(task)


# ── traffic gate ────────────────────────────────────────────────────────────


async def _keep_alive(backend, clock: Clock, generation: int, name: str) -> None:
    while True:
        await backend.heartbeat(generation, _identity(name), clock.now)
        await asyncio.sleep(0)


async def test_no_claim_while_the_revision_does_not_serve_all_traffic():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    await backend.claim(_identity("old", "rev-1"), T0)
    beat = asyncio.create_task(_keep_alive(backend, clock, 1, "old"))
    serving = {"value": False}
    check = AsyncMock(side_effect=lambda: serving["value"])
    new = _takeover(backend, clock, events, "new", "rev-2", serving_check=check)
    task = asyncio.create_task(new.run())
    await _until(lambda: check.await_count >= 10)
    assert (await backend.read()).generation == 1 and new.generation is None and new.state == "starting"

    serving["value"] = True  # the first request reached rev-2
    await _until(lambda: new.state == "waiting")
    assert new.generation == 2
    await _cancel(task, beat)


async def test_no_claim_when_the_traffic_check_fails(caplog):
    caplog.set_level(logging.INFO, logger="app.application.instance_takeover")
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    await backend.claim(_identity("old", "rev-1"), T0)
    beat = asyncio.create_task(_keep_alive(backend, clock, 1, "old"))
    check = AsyncMock(side_effect=RuntimeError("boom"))
    new = _takeover(backend, clock, events, "new", "rev-2", serving_check=check)
    task = asyncio.create_task(new.run())
    await _until(lambda: check.await_count >= 10)
    assert (await backend.read()).generation == 1 and new.generation is None
    warnings = [r for r in caplog.records if "traffic check failed" in r.getMessage()]
    assert len(warnings) == 1  # logged once, not every poll
    await _cancel(task, beat)


async def test_claims_when_the_revision_serves_all_traffic():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    old = _takeover(backend, clock, events, "old", "rev-1")
    old_task = asyncio.create_task(old.run())
    await _until(lambda: old.state == "active")
    check = AsyncMock(return_value=True)
    new = _takeover(backend, clock, events, "new", "rev-2", serving_check=check)
    new_task = asyncio.create_task(new.run())
    await _until(lambda: new.state == "active")
    check.assert_awaited()
    assert ("old", "exit") in events and new.generation == 2
    await _cancel(old_task, new_task)


async def test_claims_without_asking_when_no_older_instance_is_alive():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    await backend.claim(_identity("crashed"), T0 - timedelta(minutes=10))
    check = AsyncMock(return_value=False)
    a = _takeover(backend, clock, events, "a", serving_check=check)
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    check.assert_not_awaited()
    await _cancel(task)


# ── churn breaker ───────────────────────────────────────────────────────────


async def test_churn_breaker_stops_claiming(caplog):
    caplog.set_level(logging.ERROR, logger="app.application.instance_takeover")
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    for i in range(4):  # four claims in the last minutes
        await backend.claim(_identity(f"p{i}"), T0 - timedelta(minutes=4 - i))
    beat = asyncio.create_task(_keep_alive(backend, clock, 4, "p3"))
    check = AsyncMock(return_value=True)
    new = _takeover(backend, clock, events, "new", serving_check=check, churn_max_claims=4, churn_window_s=900)
    task = asyncio.create_task(new.run())
    await _until(lambda: new.state == "passive")
    assert new.churn_tripped and new.generation is None
    assert any("Churn breaker tripped" in r.getMessage() for r in caplog.records)
    for _ in range(50):
        await clock.sleep(60)  # even once the window has passed: tripped stays tripped
    assert (await backend.read()).generation == 4
    check.assert_not_awaited()
    await _cancel(task, beat)


async def test_churn_below_the_limit_still_claims():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    for i in range(3):
        await backend.claim(_identity(f"p{i}"), T0 - timedelta(minutes=3 - i))
    beat = asyncio.create_task(_keep_alive(backend, clock, 3, "p2"))
    new = _takeover(backend, clock, events, "new", serving_check=AsyncMock(return_value=True), churn_max_claims=4)
    task = asyncio.create_task(new.run())
    await _until(lambda: new.state == "waiting")
    assert new.generation == 4 and not new.churn_tripped
    await _cancel(task, beat)


async def test_churn_breaker_stops_yielding(caplog):
    caplog.set_level(logging.ERROR, logger="app.application.instance_takeover")
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    a = _takeover(backend, clock, events, "a", churn_max_claims=4, churn_window_s=900)
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    for i in range(4):  # 5 claims within the window: more than 4
        await backend.claim(_identity(f"x{i}"), clock.now)
    await _until(lambda: a.churn_tripped)
    for _ in range(20):
        await clock.sleep(5)
    assert a.state == "active" and ("a", "exit") not in events
    assert any("Churn breaker tripped" in r.getMessage() for r in caplog.records)
    await _cancel(task)


async def test_churn_breaker_off_with_zero():
    backend, clock, events = InMemoryInstanceGenerationBackend(), Clock(), []
    for i in range(10):
        await backend.claim(_identity(f"p{i}"), T0)
    await backend.release(list(range(1, 11)))
    a = _takeover(backend, clock, events, "a", churn_max_claims=0)
    task = asyncio.create_task(a.run())
    await _until(lambda: a.state == "active")
    assert not a.churn_tripped
    await _cancel(task)


# ── runner hub ──────────────────────────────────────────────────────────────


class _FakeWs:
    def __init__(self) -> None:
        self.closed_with: int | None = None

    async def close(self, code: int = 1000) -> None:
        self.closed_with = code

    async def send_text(self, data: str) -> None:
        pass


async def test_retire_closes_runner_sockets_with_4000_and_refuses_new_ones():
    hub = RunnerHub()
    ws = _FakeWs()
    session = RunnerSession("r1", ws)
    assert await hub.attach(session)
    pending: asyncio.Future = asyncio.get_running_loop().create_future()
    session._pending["c1"] = pending

    await hub.retire()

    assert ws.closed_with == CLOSE_SUPERSEDED
    assert not hub.is_online("r1")
    # The route's finally detaches the closed session: a step waiting on the
    # runner is not failed (it would record the failure), the process exits.
    hub.detach(session)
    assert not pending.done()

    again = _FakeWs()
    assert not await hub.attach(RunnerSession("r1", again))
    assert again.closed_with == CLOSE_SUPERSEDED and not hub.is_online("r1")


async def test_detach_still_fails_pending_requests_when_not_retired():
    hub = RunnerHub()
    session = RunnerSession("r1", _FakeWs())
    await hub.attach(session)
    pending: asyncio.Future = asyncio.get_running_loop().create_future()
    session._pending["c1"] = pending
    hub.detach(session)
    with pytest.raises(RunnerOffline):
        pending.result()


# ── settings ────────────────────────────────────────────────────────────────


def test_takeover_is_on_by_default_only_on_cloud_run_with_mongo():
    assert not Settings().instance_takeover_active()
    assert not Settings(K_SERVICE="carrier").instance_takeover_active()
    assert Settings(K_SERVICE="carrier", WORKFLOW_BACKEND="mongodb").instance_takeover_active()
    assert not Settings(K_SERVICE="carrier", WORKFLOW_BACKEND="mongodb", INSTANCE_TAKEOVER_ENABLED=False).instance_takeover_active()
    assert Settings(INSTANCE_TAKEOVER_ENABLED=True).instance_takeover_active()


def test_generation_document_is_keyed_by_service():
    assert Settings().instance_takeover_doc_key() == "carrier"
    assert Settings(K_SERVICE="carrier-staging").instance_takeover_doc_key() == "carrier-staging"
    assert Settings(K_SERVICE="carrier-staging", INSTANCE_TAKEOVER_KEY="x").instance_takeover_doc_key() == "x"


async def test_container_keys_the_mongo_backend_and_gates_on_traffic(monkeypatch):
    from app.application.instance_takeover import get_traffic_signal

    built = {}

    class FakeMongoBackend(InMemoryInstanceGenerationBackend):
        def __init__(self, uri, database, doc_id):
            super().__init__(doc_id)
            built["doc_id"] = doc_id

    monkeypatch.setattr(
        "app.infrastructure.persistence.instance_generation_backend.MongoInstanceGenerationBackend",
        FakeMongoBackend,
    )
    container = _container(
        INSTANCE_TAKEOVER_ENABLED=True, K_SERVICE="carrier-staging", INSTANCE_TAKEOVER_CLAIM_DELAY_S=3600,
    )
    container._start_takeover()
    try:
        assert built["doc_id"] == "carrier-staging"
        assert container.instance_takeover._serving_check is get_traffic_signal()
    finally:
        container._takeover_task.cancel()
        await asyncio.gather(container._takeover_task, return_exceptions=True)
    off = _container(INSTANCE_TAKEOVER_ENABLED=True, INSTANCE_TAKEOVER_TRAFFIC_GATE=False)
    off.instance_generation_backend = InMemoryInstanceGenerationBackend()
    off._start_takeover()
    try:
        assert off.instance_takeover._serving_check is None
    finally:
        off._takeover_task.cancel()
        await asyncio.gather(off._takeover_task, return_exceptions=True)


# ── traffic signal middleware ───────────────────────────────────────────────


async def _send_through(mw, scope: dict) -> None:
    await mw(scope, AsyncMock(), AsyncMock())


async def test_probes_and_loopback_calls_do_not_count_as_traffic():
    from app.application.instance_takeover import TrafficSignal
    from app.api.middleware.traffic_seen import TrafficSeenMiddleware

    signal = TrafficSignal()
    inner = AsyncMock()
    mw = TrafficSeenMiddleware(inner, probe_paths=["/health", "/ready"], signal=signal)
    remote = ("169.254.1.1", 4711)
    for scope in (
        {"type": "http", "method": "GET", "path": "/health", "client": remote},
        {"type": "http", "method": "GET", "path": "/ready", "client": remote},
        {"type": "http", "method": "GET", "path": "/health/brain", "client": remote},
        {"type": "http", "method": "POST", "path": "/mcp/datasources/", "client": ("127.0.0.1", 1)},
        {"type": "http", "method": "GET", "path": "/api/v1/runs", "client": ("::1", 1)},
        {"type": "lifespan"},
    ):
        await _send_through(mw, scope)
    assert not signal.seen and not await signal()
    assert inner.await_count == 6  # always passed through

    await _send_through(mw, {"type": "http", "method": "GET", "path": "/healthy-looking", "client": remote})
    assert signal.seen and await signal() and signal.first == "http GET /healthy-looking"


async def test_a_runner_websocket_counts_as_traffic():
    from app.application.instance_takeover import TrafficSignal
    from app.api.middleware.traffic_seen import TrafficSeenMiddleware

    signal = TrafficSignal()
    mw = TrafficSeenMiddleware(AsyncMock(), signal=signal)
    await _send_through(mw, {"type": "websocket", "path": "/api/v1/runners/connect", "client": ("10.0.0.5", 1)})
    assert signal.first == "websocket WS /api/v1/runners/connect"


async def test_the_app_marks_traffic_on_a_real_request(monkeypatch):
    from httpx import ASGITransport, AsyncClient

    from app.application.instance_takeover import TrafficSignal
    from app.api.middleware import traffic_seen
    from fastapi import FastAPI

    signal = TrafficSignal()
    monkeypatch.setattr(traffic_seen, "get_traffic_signal", lambda: signal)
    app = FastAPI()
    app.add_middleware(traffic_seen.TrafficSeenMiddleware)

    @app.get("/health")
    async def health():
        return {}

    @app.get("/x")
    async def x():
        return {}

    transport = ASGITransport(app=app, client=("203.0.113.9", 1234))
    async with AsyncClient(transport=transport, base_url="http://t") as client:
        assert (await client.get("/health")).status_code == 200
        assert not signal.seen
        assert (await client.get("/nope")).status_code == 404  # refused requests count too
    assert signal.seen


# ── container ───────────────────────────────────────────────────────────────


def _container(**settings_kw) -> ApplicationContainer:
    settings = Settings(mcp_datasources_enabled=False, **settings_kw)
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.start = AsyncMock()
    mcp.stop = AsyncMock()
    run_repository = AsyncMock()
    run_repository.list_incomplete = AsyncMock(return_value=[])
    run_repository.list_recovery_candidates = AsyncMock(return_value=[])
    mongo_provider = MagicMock()
    mongo_provider.close = AsyncMock()
    return ApplicationContainer(
        settings=settings,
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
        yaml_graph_registry=MagicMock(),
        mongo_provider=mongo_provider,
        run_repository=run_repository,
        openhands=MagicMock(spec=OpenHandsAdapter),
        workflow_backend=None,
        data_source_backend=None,
    )


def _schedules_running(container: ApplicationContainer) -> bool:
    return container.schedules is not None and container.schedules.running


async def test_container_defers_schedulers_and_recovery_until_it_holds_the_generation():
    container = _container(
        INSTANCE_TAKEOVER_ENABLED=True, INSTANCE_TAKEOVER_CLAIM_DELAY_S=0, INSTANCE_TAKEOVER_POLL_S=0.5,
    )
    backend = InMemoryInstanceGenerationBackend()
    # A predecessor that is alive and has not handed over yet.
    await backend.claim(_identity("old"), datetime.now(timezone.utc))
    container.instance_generation_backend = backend
    await container.startup()
    try:
        await asyncio.sleep(0.05)
        # No request has reached it yet: it does not even claim.
        assert container.instance_takeover.state == "starting"
        assert (await backend.read()).generation == 1
        get_traffic_signal().mark("http GET /api/v1/runs")
        for _ in range(40):
            if container.instance_takeover.state != "starting":
                break
            await asyncio.sleep(0.1)
        assert container.instance_takeover.state == "waiting"
        assert not _schedules_running(container)
        assert container._recover_task is None
        container.run_repository.list_recovery_candidates.assert_not_awaited()

        await backend.release([1])  # the old process hands over
        for _ in range(40):
            if container.instance_takeover.state == "active":
                break
            await asyncio.sleep(0.1)
        assert container.instance_takeover.state == "active"
        assert _schedules_running(container)
        await container._recover_task
        container.run_repository.list_recovery_candidates.assert_awaited_once()
    finally:
        await container.shutdown()
    assert (await backend.read()).live == []


async def test_container_falls_back_when_the_takeover_task_dies(monkeypatch, caplog):
    from app.application.instance_takeover import InstanceTakeover

    caplog.set_level(logging.ERROR, logger="app.core.container")

    async def boom(self) -> None:
        raise RuntimeError("takeover bug")

    monkeypatch.setattr(InstanceTakeover, "run", boom)
    container = _container(INSTANCE_TAKEOVER_ENABLED=True)
    container.instance_generation_backend = InMemoryInstanceGenerationBackend()
    await container.startup()
    try:
        for _ in range(20):
            if container._recover_task is not None:
                break
            await asyncio.sleep(0.01)
        assert _schedules_running(container)
        assert container._recover_task is not None
        await container._recover_task
        container.run_repository.list_recovery_candidates.assert_awaited_once()
        died = [r for r in caplog.records if "takeover task ended unexpectedly" in r.getMessage()]
        assert died and died[0].exc_info and "takeover bug" in str(died[0].exc_info[1])
    finally:
        await container.shutdown()


async def test_container_does_not_fall_back_after_a_yield(caplog):
    caplog.set_level(logging.ERROR, logger="app.core.container")
    container = _container()
    container.instance_takeover = MagicMock(state="yielded")

    async def done() -> None:
        return None

    task = asyncio.create_task(done())
    await task
    container._on_takeover_task_done(task)
    assert container._recover_task is None and not _schedules_running(container)
    assert not caplog.records


async def test_container_yield_stops_work_and_hands_runs_over(monkeypatch):
    container = _container()
    hub = RunnerHub()
    monkeypatch.setattr("app.application.runners._hub", hub)
    ws = _FakeWs()
    await hub.attach(RunnerSession("r1", ws))
    container._build_schedules()
    container.schedules.start()
    container.live_runners["run-1"] = MagicMock()
    container.run_repository.reset_recovery_attempts = AsyncMock()

    await container._on_takeover_yield()
    assert not _schedules_running(container)
    assert hub.retired and ws.closed_with == CLOSE_SUPERSEDED
    container.run_repository.reset_recovery_attempts.assert_awaited_once_with("run-1")


async def test_recovery_skips_runs_this_process_already_executes():
    from app.infrastructure.persistence.mongo import RecoveryCandidate

    container = _container()
    container.live_runners["run-1"] = MagicMock()
    container.run_repository.list_recovery_candidates = AsyncMock(
        return_value=[RecoveryCandidate(id="run-1", graph_id="wf", status="running")],
    )
    await container._recover_incomplete_runs()
    container.run_repository.begin_recovery.assert_not_awaited()
