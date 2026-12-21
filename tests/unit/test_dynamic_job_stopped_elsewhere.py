"""A dynamic job attempt stopped from outside its executor (prod, v1.2.291).

restart_from_step ran the workflow without holding the run's lease, so a
minute later the takeover sweeper of the same pod "recovered" it while it
still ran: it closed the job attempt (revoking its agent's credentials) and
resumed the parent, which found the still-running attempt in the process's
hub and adopted the result the agent, working on blind, reported 10 minutes
later.
"""
from __future__ import annotations

import asyncio
from datetime import datetime, timezone
from typing import Any
from unittest.mock import AsyncMock, MagicMock

from app.application.run_ownership import RunOwnershipService, TakeoverSweeper
from app.domain.models.dynamic import DynamicConfig, Job, JobAttempt
from app.domain.models.graph_run import GraphRun
from app.infrastructure.orchestration.dynamic.node import make_job_runner
from app.infrastructure.persistence.mongo import (
    MongoGraphRunRepository,
    OwnershipToken,
    RecoveryCandidate,
)


def _repo() -> AsyncMock:
    repo = AsyncMock(spec=MongoGraphRunRepository)
    repo.acquire_ownership.return_value = OwnershipToken("r", "me", 1, datetime.now(timezone.utc))
    repo.renew_ownership.return_value = True
    repo.release_ownership.return_value = True
    return repo


def _candidate(run_id: str) -> RecoveryCandidate:
    return RecoveryCandidate(id=run_id, graph_id="wf", status="running")


async def test_a_run_restarted_through_the_api_is_held_so_the_sweeper_leaves_it_alone(monkeypatch):
    from app.api.routes import workflows

    repo = _repo()
    own = RunOwnershipService(repo, owner_id="me")
    recover = AsyncMock()
    close_job = AsyncMock()
    sweeper = TakeoverSweeper(repo, own, recover=recover, quarantine=AsyncMock(), close_job=close_job)
    repo.list_takeover_candidates.return_value = [_candidate("r")]
    repo.list_open_job_runs.return_value = []
    run = GraphRun(id="r", graph_id="wf", status="running")
    runner = MagicMock()
    runner._run_ownership = own
    swept: list[str] = []

    async def executing(*_: Any) -> None:
        # The run executes for minutes without a write; the sweeper passes by.
        swept.extend(await sweeper.sweep_once())

    monkeypatch.setattr(workflows, "_stream_graph_unheld", executing)
    await workflows._stream_graph(runner, run, MagicMock(), None)

    assert swept == []
    repo.claim_for_takeover.assert_not_awaited()
    recover.assert_not_awaited()
    close_job.assert_not_awaited()
    repo.release_ownership.assert_awaited_once_with("r", "me", 1)


async def test_taking_a_run_over_stops_its_attempts_still_running_in_this_process():
    from app.infrastructure.orchestration.dynamic import hub as hubs

    repo = _repo()
    own = RunOwnershipService(repo, owner_id="me")
    repo.list_takeover_candidates.return_value = [_candidate("r")]
    repo.claim_for_takeover.return_value = GraphRun(id="r", graph_id="wf", status="running", epoch=2)
    repo.list_open_job_runs.return_value = []
    sweeper = TakeoverSweeper(repo, own, recover=AsyncMock(), quarantine=AsyncMock(), close_job=AsyncMock())
    hub = hubs.hub_for("r", "build")
    attempt = asyncio.create_task(asyncio.sleep(60))
    hub._tasks[("job", 1)] = attempt
    try:
        assert await sweeper.sweep_once() == ["r"]
        await asyncio.sleep(0)
        assert attempt.cancelled()
        assert ("r", "build") not in hubs._HUBS
    finally:
        attempt.cancel()
        hubs.drop_hub("r", "build")


async def test_the_result_of_an_attempt_closed_while_its_agent_worked_is_not_adopted(monkeypatch):
    import app.services.agent_cleanup as agent_cleanup
    import app.steps.agent_executor as agent_executor

    repo = AsyncMock(spec=MongoGraphRunRepository)
    runs: dict[str, GraphRun] = {}

    async def create(run: GraphRun) -> GraphRun:
        runs[run.id] = run
        return run

    async def get(run_id: str) -> GraphRun | None:
        return runs.get(run_id)

    repo.create.side_effect = create
    repo.get.side_effect = get

    async def agent_step(step: dict[str, Any], state: dict[str, Any], agents: Any, run_id: str, *_: Any, **__: Any) -> dict[str, Any]:
        # The parent was taken over while the agent worked: its job run was
        # closed (close_job_run), then the agent reported anyway.
        runs[run_id].status = "cancelled"
        return {"summary": "GitHub MCP rejected its Authorization header"}

    cleanup = AsyncMock()
    monkeypatch.setattr(agent_executor, "execute_agent_step", agent_step)
    monkeypatch.setattr(agent_cleanup, "cleanup_run_agents", cleanup)
    runner = MagicMock()
    runner.id = "wf"
    runner._current_run_repository = repo
    runner._callback_base_url = ""
    config = DynamicConfig.model_validate({"agent_pool": [{"agent_id": "coder", "categories": ["execution"]}]})
    run_job = make_job_runner(runner, {"id": "build", "type": "dynamic"}, config, "parent-1")
    job = Job(id="fix", category="execution", agent_id="coder", prompt="fix the bump", status="running")

    outcome = await run_job(job, JobAttempt(n=1), {"task": "fix the bump"}, AsyncMock())

    assert (outcome.status, outcome.error, outcome.output) == ("failed", "cancelled", None)
    (child,) = runs.values()
    closed = repo.update.await_args.args[0]
    assert closed.id == child.id and closed.status == "cancelled"
    cleanup.assert_awaited_once()
