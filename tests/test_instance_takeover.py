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

from app.application.instance_takeover import InstanceTakeover
from app.application.runners import CLOSE_SUPERSEDED, RunnerHub, RunnerOffline, RunnerSession
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.instance_generation import InstanceIdentity
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.instance_generation_backend import InMemoryInstanceGenerationBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider

T0 = datetime(2026, 12, 17, 10, 0, tzinfo=timezone.utc)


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
        assert container.instance_takeover.state == "waiting"
        assert not container.cron_scheduler._scheduler.running
        assert container._recover_task is None
        container.run_repository.list_recovery_candidates.assert_not_awaited()

        await backend.release([1])  # the old process hands over
        for _ in range(40):
            if container.instance_takeover.state == "active":
                break
            await asyncio.sleep(0.1)
        assert container.instance_takeover.state == "active"
        assert container.cron_scheduler._scheduler.running
        await container._recover_task
        container.run_repository.list_recovery_candidates.assert_awaited_once()
    finally:
        await container.shutdown()
    assert (await backend.read()).live == []


async def test_container_yield_stops_work_and_hands_runs_over(monkeypatch):
    container = _container()
    hub = RunnerHub()
    monkeypatch.setattr("app.application.runners._hub", hub)
    ws = _FakeWs()
    await hub.attach(RunnerSession("r1", ws))
    container.cron_scheduler.start()
    container.live_runners["run-1"] = MagicMock()
    container.run_repository.reset_recovery_attempts = AsyncMock()

    await container._on_takeover_yield()
    await asyncio.sleep(0)  # AsyncIOScheduler stops on the next loop turn

    assert not container.cron_scheduler._scheduler.running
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
