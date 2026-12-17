"""RunOwnershipService and its call sites, against a mocked run repository."""
from __future__ import annotations

import asyncio
from datetime import datetime, timezone
from unittest.mock import AsyncMock, MagicMock

import pytest

from app.application.run_ownership import RunOwnershipService
from app.domain.exceptions import RunBusyError, RunOwnershipLostError
from app.domain.models.graph_run import GraphRun
from app.infrastructure.persistence.mongo import MongoGraphRunRepository, OwnershipState, OwnershipToken


def _repo() -> AsyncMock:
    repo = AsyncMock(spec=MongoGraphRunRepository)
    repo.acquire_ownership.return_value = OwnershipToken("r", "me", 1, datetime.now(timezone.utc))
    repo.renew_ownership.return_value = True
    repo.release_ownership.return_value = True
    return repo


def _run() -> GraphRun:
    return GraphRun(id="r", graph_id="wf", status="running")


async def test_hold_claims_and_releases():
    repo = _repo()
    own = RunOwnershipService(repo, owner_id="me")
    run = _run()
    async with own.hold(run):
        assert own.owns("r") and run.owner_id == "me" and run.epoch == 1
    assert not own.owns("r") and run.owner_id is None
    repo.release_ownership.assert_awaited_once_with("r", "me", 1)


async def test_hold_is_reentrant_in_one_task_but_not_across_tasks():
    repo = _repo()
    own = RunOwnershipService(repo, owner_id="me")
    run = _run()
    async with own.hold(run):
        async with own.hold(run):
            pass
        assert own.owns("r")

        async def other() -> None:
            async with own.hold(_run()):
                pass

        with pytest.raises(RunBusyError):
            await asyncio.create_task(other())
    repo.acquire_ownership.assert_awaited_once()


async def test_busy_elsewhere_with_newer_epoch_refuses_at_once():
    repo = _repo()
    repo.acquire_ownership.return_value = None
    repo.get_ownership.return_value = OwnershipState("r", "running", "peer", 5, None)
    own = RunOwnershipService(repo, owner_id="me", acquire_wait_s=10)
    with pytest.raises(RunBusyError, match="changed hands"):
        async with own.hold(_run()):
            pass


async def test_finished_run_is_not_executed():
    repo = _repo()
    repo.acquire_ownership.return_value = None
    repo.get_ownership.return_value = OwnershipState("r", "completed", None, 0, None)
    own = RunOwnershipService(repo, owner_id="me")
    with pytest.raises(RunBusyError, match="completed"):
        async with own.hold(_run()):
            pass


async def test_lost_lease_cancels_the_execution():
    repo = _repo()
    own = RunOwnershipService(repo, owner_id="me")
    started = asyncio.Event()

    async def execute() -> None:
        async with own.hold(_run()):
            started.set()
            await asyncio.sleep(60)

    task = asyncio.create_task(execute())
    await started.wait()
    repo.renew_ownership.return_value = False
    await own.heartbeat_once()
    with pytest.raises(RunOwnershipLostError):
        await task
    repo.release_ownership.assert_not_awaited()  # not ours any more


async def test_stop_hands_runs_over():
    repo = _repo()
    own = RunOwnershipService(repo, owner_id="me")
    started = asyncio.Event()

    async def execute() -> None:
        async with own.hold(_run()):
            started.set()
            await asyncio.sleep(60)

    task = asyncio.create_task(execute())
    await started.wait()
    own.start()
    await own.stop()
    with pytest.raises(RunOwnershipLostError):
        await task
    repo.release_ownership.assert_awaited_once_with("r", "me", 1, expire_only=True)


async def test_stream_graph_to_pause_does_not_execute_a_run_held_elsewhere():
    from app.infrastructure.orchestration import yaml_graph

    repo = _repo()
    repo.acquire_ownership.return_value = None
    repo.get_ownership.return_value = OwnershipState("r", "running", "peer", 3, None)
    own = RunOwnershipService(repo, owner_id="me")
    runner = MagicMock()
    runner._run_ownership = own
    await yaml_graph.stream_graph_to_pause(runner, _run(), repo, {"request": "x"})
    runner.graph.astream.assert_not_called()
    repo.update.assert_not_awaited()


async def test_terminate_fences_the_executor_first():
    from app.application.run_control import terminate_run

    repo = _repo()
    run = _run()
    repo.get.return_value = run
    repo.acquire_ownership.return_value = OwnershipToken("r", "me", 7, None)
    repo.list_children.return_value = []
    own = RunOwnershipService(repo, owner_id="me")
    container = MagicMock()
    container.run_repository = repo
    container.run_ownership = own
    container.workflow_backend = None
    container.live_runners = {}
    container.approval_service = None
    with pytest.MonkeyPatch.context() as mp:
        mp.setattr("app.services.agent_cleanup.cleanup_run_agents", AsyncMock())
        result = await terminate_run(container, "r")
    assert result.status == "failed"
    repo.acquire_ownership.assert_awaited_once()
    assert repo.acquire_ownership.await_args.kwargs.get("force") is True
    repo.update.assert_awaited()
    repo.release_ownership.assert_awaited_with("r", "me", 7)
