"""Two carrier "replicas" in one process, sharing the test MongoDB.

Each replica is its own RunOwnershipService / ScheduleService (own owner id)
over the same collections, which is all that distinguishes two pods. Proves:

* a cron fire runs exactly once, however many replicas poll, and a fire whose
  replica died mid-fire is re-run without starting a second run;
* a run whose replica stopped heartbeating is taken over by the other, and the
  old replica's writes are fenced out;
* terminate stops a run executing on another replica;
* a resume on a second replica waits for the first to let go.
"""
from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone
from unittest.mock import MagicMock

import pytest
from motor.motor_asyncio import AsyncIOMotorClient

from app.application.run_ownership import RunOwnershipService, TakeoverSweeper
from app.application.schedules import ScheduleFire, ScheduleService, ScheduleSpec
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.exceptions import RunBusyError, RunOwnershipLostError, StaleRunWriteError
from app.domain.models.graph_run import GraphRun
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.persistence.mongo import DuplicateTriggerError, MongoClientProvider, MongoGraphRunRepository
from app.infrastructure.persistence.schedule_backend import MongoScheduleBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.integration.conftest import make_mock_llm

_MONGO_URI = "mongodb://localhost:27017"
_TEST_DB = "test_distributed_runs"

pytestmark = pytest.mark.asyncio


@pytest.fixture
async def repo():
    client = AsyncIOMotorClient(_MONGO_URI)
    col = client[_TEST_DB]["graph_runs"]
    await col.delete_many({})
    repository = MongoGraphRunRepository(col)
    await repository.ensure_indexes()
    yield repository
    client.close()


@pytest.fixture
async def schedule_backends():
    a = MongoScheduleBackend(_MONGO_URI, _TEST_DB)
    b = MongoScheduleBackend(_MONGO_URI, _TEST_DB)
    await a._col.delete_many({})
    await a.ensure_indexes()
    yield a, b
    await a._col.delete_many({})
    await a.close()
    await b.close()


def _run(run_id: str = "run-1", **kw) -> GraphRun:
    return GraphRun(id=run_id, graph_id="wf", status="running", **kw)


# ── cron: exactly once ───────────────────────────────────────────────────────


async def test_cron_fire_runs_exactly_once_across_replicas(schedule_backends, repo):
    backend_a, backend_b = schedule_backends
    started: list[str] = []

    async def fire_handler(fire: ScheduleFire) -> str:
        # What the container's cron handler does: one run per fire key.
        run = _run(f"run-{len(started)}-{fire.fire_at.isoformat()}", trigger_message_id=f"cron:wf:t:{fire.fire_at.isoformat()}")
        try:
            await repo.create(run)
        except DuplicateTriggerError:
            return "duplicate"
        started.append(fire.fire_key)
        return "started"

    replicas = []
    for name, backend in (("a", backend_a), ("b", backend_b)):
        svc = ScheduleService(backend, owner_id=f"replica-{name}", claim_ttl_s=60)
        svc.register_handler("workflow.cron", fire_handler)
        replicas.append(svc)

    t0 = datetime(2026, 1, 1, 8, 59, 30, tzinfo=timezone.utc)
    spec = ScheduleSpec(id="cron:wf:t", kind="cron", handler="workflow.cron", cron="* * * * *", workflow_id="wf", step_id="t")
    # Both replicas sync the same workflow: one schedule document.
    await asyncio.gather(*(svc.ensure(spec, now=t0) for svc in replicas))
    assert len(await backend_a.list()) == 1

    # Five minutes of polling by both replicas, racing on every tick.
    for minute in range(5):
        now = datetime(2026, 1, 1, 9, minute, 1, tzinfo=timezone.utc)
        for _ in range(3):
            await asyncio.gather(*(svc.tick(now, wait=True) for svc in replicas))

    assert len(started) == 5
    assert len(set(started)) == 5
    assert await repo._collection.count_documents({}) == 5
    stored = await backend_a.get("cron:wf:t")
    assert stored is not None and stored.inflight is None
    assert stored.next_fire_at == datetime(2026, 1, 1, 9, 5, tzinfo=timezone.utc)


async def test_fire_of_a_dead_replica_is_rerun_without_a_second_run(schedule_backends, repo):
    backend_a, backend_b = schedule_backends
    runs_started = 0

    async def fire_handler(fire: ScheduleFire) -> str:
        nonlocal runs_started
        try:
            await repo.create(_run(f"run-{fire.attempt}", trigger_message_id=f"cron:wf:t:{fire.fire_at.isoformat()}"))
        except DuplicateTriggerError:
            return "duplicate"
        runs_started += 1
        if fire.attempt == 1:
            # Replica A dies right after starting the run, before recording the fire.
            raise asyncio.CancelledError
        return "started"

    a = ScheduleService(backend_a, owner_id="replica-a", claim_ttl_s=0.2)
    b = ScheduleService(backend_b, owner_id="replica-b", claim_ttl_s=0.2)
    for svc in (a, b):
        svc.register_handler("workflow.cron", fire_handler)
    spec = ScheduleSpec(id="cron:wf:t", kind="cron", handler="workflow.cron", cron="* * * * *", workflow_id="wf", step_id="t")
    await a.ensure(spec, now=datetime(2026, 1, 1, 8, 59, 30, tzinfo=timezone.utc))

    now = datetime(2026, 1, 1, 9, 0, 1, tzinfo=timezone.utc)
    fired = await a.tick(now, wait=True)
    assert len(fired) == 1
    stuck = await backend_a.get("cron:wf:t")
    assert stuck is not None and stuck.inflight is not None and stuck.inflight.owner_id == "replica-a"

    await asyncio.sleep(0.4)  # A's claim runs out
    refired = await b.tick(datetime.now(timezone.utc), wait=True)
    assert [f.fire_at for f in refired] == [fired[0].fire_at]
    assert refired[0].attempt == 2
    done = await backend_b.get("cron:wf:t")
    assert done is not None and done.inflight is None and done.last_result == "duplicate"
    assert runs_started == 1
    assert await repo._collection.count_documents({}) == 1


async def test_disabled_schedule_does_not_fire_and_reenabling_skips_the_gap(schedule_backends):
    backend_a, _ = schedule_backends
    fires: list[datetime] = []

    async def handler(fire: ScheduleFire) -> None:
        fires.append(fire.fire_at)

    svc = ScheduleService(backend_a, owner_id="replica-a")
    svc.register_handler("workflow.cron", handler)
    spec = ScheduleSpec(id="cron:wf:t", kind="cron", handler="workflow.cron", cron="0 * * * *", workflow_id="wf", step_id="t")
    await svc.ensure(spec.model_copy(update={"enabled": False}), now=datetime(2026, 1, 1, 8, 30, tzinfo=timezone.utc))
    await svc.tick(datetime(2026, 1, 1, 12, 0, 5, tzinfo=timezone.utc), wait=True)
    assert fires == []
    # Switched on at 12:10: first fire 13:00, not a catch-up of 09:00-12:00.
    await svc.ensure(spec, now=datetime(2026, 1, 1, 12, 10, tzinfo=timezone.utc))
    stored = await backend_a.get("cron:wf:t")
    assert stored is not None and stored.next_fire_at == datetime(2026, 1, 1, 13, 0, tzinfo=timezone.utc)


# ── run ownership: takeover and fencing ──────────────────────────────────────


async def test_takeover_after_lease_expiry_fences_the_stale_writer(repo):
    a = RunOwnershipService(repo, owner_id="replica-a", lease_ttl_s=0.3, heartbeat_s=3600)
    b = RunOwnershipService(repo, owner_id="replica-b", lease_ttl_s=30, heartbeat_s=3600)
    await repo.create(_run())
    run_a = await repo.get("run-1")
    assert run_a is not None

    recovered: list[GraphRun] = []

    async def recover(run: GraphRun) -> None:
        recovered.append(run)

    sweeper_b = TakeoverSweeper(
        repo, b, recover=recover, quarantine=MagicMock(), close_job=MagicMock(),
        unowned_grace_s=60, max_attempts=3,
    )

    with pytest.raises(RunOwnershipLostError):
        async with a.hold(run_a):
            assert run_a.owner_id == "replica-a" and run_a.epoch == 1
            run_a.state = {"progress": "A step 1"}
            await repo.update(run_a)  # A owns it: the write goes through
            # B finds nothing to take over while A's lease is live.
            assert await sweeper_b.sweep_once() == []
            # A freezes (no heartbeat) past its lease; B takes over.
            await asyncio.sleep(0.5)
            assert await sweeper_b.sweep_once() == ["run-1"]
            assert recovered[0].owner_id == "replica-b" and recovered[0].epoch == 2
            assert recovered[0].recovery_attempts == 1
            # A wakes up and writes: refused, B's state is kept.
            run_a.state = {"progress": "A step 2 (stale)"}
            with pytest.raises(StaleRunWriteError):
                await repo.update(run_a)
            # A's heartbeat notices too: the run is given up and A's execution
            # (this very block) is cancelled.
            await a.heartbeat_once()
            assert not a.owns("run-1")
            await asyncio.sleep(1)
            raise AssertionError("not cancelled")  # pragma: no cover

    stored = await repo.get("run-1")
    assert stored is not None
    assert stored.owner_id == "replica-b" and stored.epoch == 2
    assert stored.state == {"progress": "A step 1"}
    # B, now the owner, writes fine.
    recovered[0].state = {"progress": "B step 2"}
    await repo.update(recovered[0])
    assert (await repo.get("run-1")).state == {"progress": "B step 2"}  # type: ignore[union-attr]


async def test_terminate_on_another_replica_stops_the_executing_task(repo):
    a = RunOwnershipService(repo, owner_id="replica-a", lease_ttl_s=30, heartbeat_s=3600)
    b = RunOwnershipService(repo, owner_id="replica-b", lease_ttl_s=30, heartbeat_s=3600)
    await repo.create(_run())
    run_a = await repo.get("run-1")
    entered = asyncio.Event()

    async def execute() -> None:
        async with a.hold(run_a):  # type: ignore[arg-type]
            entered.set()
            await asyncio.sleep(30)  # a long step

    task = asyncio.create_task(execute())
    await entered.wait()
    token = await b.force_claim("run-1", "terminated by user")
    assert token is not None and token.epoch == 2
    await a.heartbeat_once()  # A's next heartbeat finds the run gone
    with pytest.raises(RunOwnershipLostError):
        await asyncio.wait_for(task, 5)


async def test_resume_on_second_replica_waits_for_the_first_to_let_go(repo):
    a = RunOwnershipService(repo, owner_id="replica-a", lease_ttl_s=30)
    b = RunOwnershipService(repo, owner_id="replica-b", lease_ttl_s=30, acquire_wait_s=5, acquire_poll_s=0.05)
    await repo.create(_run())
    run_a = await repo.get("run-1")
    run_b = await repo.get("run-1")
    order: list[str] = []

    async def a_pauses() -> None:
        async with a.hold(run_a):  # type: ignore[arg-type]
            await asyncio.sleep(0.3)
            order.append("a released")

    async def b_resumes() -> None:
        await asyncio.sleep(0.05)
        # The copy B read is stale in epoch terms only once A changed hands;
        # A's claim bumped it, so B reloads as a real resume path does.
        fresh = await repo.get("run-1")
        async with b.hold(fresh):  # type: ignore[arg-type]
            order.append("b holds")

    await asyncio.gather(a_pauses(), b_resumes())
    assert order == ["a released", "b holds"]
    # The copy loaded before A claimed is outdated and refused outright.
    with pytest.raises(RunBusyError):
        async with b.hold(run_b):  # type: ignore[arg-type]
            pass


# ── end to end: a run of a dead replica finishes on the other ───────────────


_SIMPLE_GRAPH = {
    "id": "wf",
    "steps": [
        {"id": "step1", "type": "llm", "output_key": "answer", "system_prompt": "Answer.", "user_template": "{request}"},
        {"id": "step2", "type": "llm", "output_key": "final", "system_prompt": "Finish.", "user_template": "{answer}"},
    ],
}


def _container(owner: str, mongo_provider: MongoClientProvider) -> ApplicationContainer:
    llm = make_mock_llm(text_responses=["first", "second"])
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    mcp.get_tools = MagicMock(return_value=[])
    runner = YamlGraphRunner(_SIMPLE_GRAPH, llm=llm, mcp_tools_provider=mcp)
    repo = mongo_provider.get_repository()
    container = ApplicationContainer(
        settings=Settings(mongodb_uri=_MONGO_URI, mongodb_database=_TEST_DB, openhands_mock_mode=True, environment="test"),
        llm=llm,
        mcp_tools_provider=mcp,
        yaml_graph_registry=YamlGraphRegistry({runner.id: runner}),
        mongo_provider=mongo_provider,
        run_repository=repo,
        openhands=MagicMock(spec=OpenHandsAdapter),
        run_ownership=RunOwnershipService(repo, owner_id=owner, lease_ttl_s=30, heartbeat_s=3600),
    )
    return container


async def test_run_abandoned_by_a_dead_replica_completes_on_the_other():
    mongo_provider = MongoClientProvider(Settings(mongodb_uri=_MONGO_URI, mongodb_database=_TEST_DB, environment="test"))
    repo = mongo_provider.get_repository()
    await repo._collection.delete_many({})
    try:
        b = _container("replica-b", mongo_provider)
        run = GraphRun(
            id="run-e2e", graph_id="wf", user_request="hello", status="running",
            workflow_definition=_SIMPLE_GRAPH, step_statuses={"step1": "pending", "step2": "pending"},
        )
        await repo.create(run)
        # Replica A claimed it and died: its lease is already over.
        token = await repo.acquire_ownership("run-e2e", "replica-a", 0, 0.01)
        assert token is not None
        await asyncio.sleep(0.05)

        taken = await b._takeover_sweeper().sweep_once()
        assert taken == ["run-e2e"]
        for _ in range(100):
            current = await repo.get("run-e2e")
            if current is not None and current.status == "completed" and current.owner_id is None:
                break
            await asyncio.sleep(0.05)
        assert current is not None and current.status == "completed"
        assert current.owner_id is None  # let go once finished
        assert current.epoch >= 2
        assert current.step_statuses == {"step1": "finished", "step2": "finished"}
        # A's stale copy can no longer write.
        stale = run.model_copy(update={"owner_id": "replica-a", "epoch": token.epoch, "status": "failed"})
        with pytest.raises(StaleRunWriteError):
            await repo.update(stale)
    finally:
        await repo._collection.delete_many({})
        await mongo_provider.close()


async def test_crash_looping_run_is_quarantined_not_taken_over(repo):
    b = RunOwnershipService(repo, owner_id="replica-b")
    await repo.create(_run(recovery_attempts=3))
    await repo._collection.update_one(
        {"_id": "run-1"}, {"$set": {"updated_at": datetime.now(timezone.utc) - timedelta(hours=1)}},
    )
    quarantined: list[str] = []

    async def quarantine(c) -> None:
        quarantined.append(c.id)

    recover = MagicMock()
    sweeper = TakeoverSweeper(repo, b, recover=recover, quarantine=quarantine, close_job=MagicMock(), max_attempts=3)
    assert await sweeper.sweep_once() == []
    assert quarantined == ["run-1"]
    recover.assert_not_called()
