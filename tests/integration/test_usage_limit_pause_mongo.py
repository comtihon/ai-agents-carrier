"""A usage-limit pause on a real run document survives a takeover by another replica."""
from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone
from unittest.mock import MagicMock

import pytest
from motor.motor_asyncio import AsyncIOMotorClient

from app.application.run_ownership import RunOwnershipService, TakeoverSweeper
from app.domain.exceptions import RunOwnershipLostError, StaleRunWriteError
from app.domain.models.graph_run import GraphRun, RunPause
from app.infrastructure.orchestration.usage_limits import save_pause
from app.infrastructure.persistence.mongo import MongoGraphRunRepository

_MONGO_URI = "mongodb://localhost:27017"
_TEST_DB = "test_usage_limit_pause"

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


async def test_pause_is_persisted_and_read_back_by_the_replica_that_takes_over(repo):
    now = datetime.now(timezone.utc).replace(microsecond=0)
    resume = now + timedelta(hours=1)
    a = RunOwnershipService(repo, owner_id="replica-a", lease_ttl_s=0.3, heartbeat_s=3600)
    b = RunOwnershipService(repo, owner_id="replica-b", lease_ttl_s=30, heartbeat_s=3600)
    await repo.create(GraphRun(id="run-1", graph_id="wf", status="running"))
    run_a = await repo.get("run-1")
    assert run_a is not None

    recovered: list[GraphRun] = []

    async def recover(run: GraphRun) -> None:
        recovered.append(run)

    sweeper = TakeoverSweeper(repo, b, recover=recover, quarantine=MagicMock(), close_job=MagicMock(), unowned_grace_s=60)

    with pytest.raises(RunOwnershipLostError):
        async with a.hold(run_a):
            await save_pause(run_a, repo, RunPause(step_id="fix", agent_id="coder", resume_at=resume, since=now))
            # A full-run write keeps it too.
            await repo.update(run_a)
            # Replica A dies while waiting; B takes the run over.
            await asyncio.sleep(0.5)
            assert await sweeper.sweep_once() == ["run-1"]
            # A's late clear of the pause is fenced out.
            with pytest.raises(StaleRunWriteError):
                await save_pause(run_a, repo, None)
            await a.heartbeat_once()
            await asyncio.sleep(1)
            raise AssertionError("not cancelled")  # pragma: no cover

    taken = recovered[0]
    assert taken.pause is not None and taken.pause.step_id == "fix"
    assert taken.pause.resume_at == resume and taken.pause.since == now
    # The new owner clears it once the step ran again.
    await save_pause(taken, repo, None)
    stored = await repo.get("run-1")
    assert stored is not None and stored.pause is None
