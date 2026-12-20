"""Static agent steps and the runtime quota queue: fail_on_quota, parking, FIFO resume."""

from __future__ import annotations

import asyncio
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from typing import Any
from unittest.mock import MagicMock, patch

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.application.quota_queue import QuotaQueue, set_quota_queue
from app.domain.models.graph_run import GraphRun
from app.infrastructure.orchestration import usage_limits as ul
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner, stream_graph_to_pause
from app.infrastructure.persistence.quota_lock_backend import InMemoryQuotaLockStore
from app.infrastructure.tools.mcp_client import McpToolsProvider

NOW = datetime(2026, 12, 20, 16, 0, tzinfo=timezone.utc)
LIMIT = "Claude AI usage limit reached|" + str(int((NOW + timedelta(hours=1)).timestamp()))
RESUME = NOW + timedelta(hours=1, seconds=120)
KEY = "agent:coder"


class FakeClock(ul.Clock):
    def __init__(self, now: datetime) -> None:
        self.t = now

    def now(self) -> datetime:
        return self.t

    async def sleep(self, seconds: float) -> None:
        self.t += timedelta(seconds=seconds)
        await asyncio.sleep(0)


@pytest.fixture
def clock():
    fake = FakeClock(NOW)
    ul.set_clock(fake)
    yield fake
    ul.set_clock(None)


class Repo:
    def __init__(self) -> None:
        self.runs: dict[str, GraphRun] = {}

    async def get(self, run_id: str) -> GraphRun | None:
        return self.runs.get(run_id)

    async def update(self, run: GraphRun) -> None:
        self.runs[run.id] = run

    async def set_pause(self, run_id: str, pause: dict | None, epoch: int | None = None) -> None:
        return None

    async def claim_quota_resume(self, run_id: str) -> GraphRun | None:
        run = self.runs.get(run_id)
        if run is None or run.status != "waiting_quota":
            return None
        run.status = "running"
        return run


class World:
    """Runs of one workflow, each with its own runner, and the quota queue resuming them."""

    def __init__(self, fail_on_quota: bool, **step: Any) -> None:
        self.repo = Repo()
        self.runners: dict[str, YamlGraphRunner] = {}
        self.fail_on_quota = fail_on_quota
        self.step = step
        self.queue = QuotaQueue(InMemoryQuotaLockStore(), resume=self.resume, run_status=self.status)
        set_quota_queue(self.queue)

    def runner(self, run: GraphRun) -> YamlGraphRunner:
        mcp = MagicMock(spec=McpToolsProvider)
        mcp.get_tool = MagicMock(return_value=None)
        runner = YamlGraphRunner(
            {
                "id": "wf", "fail_on_quota": self.fail_on_quota,
                "steps": [{"id": "fix", "type": "claude-agent", "agent_id": "coder", "output_key": "fix_out", **self.step}],
            },
            llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
            mcp_tools_provider=mcp,
        )
        runner._agent_backend = MagicMock()
        runner._agent_backend.get = _no_agent
        return runner

    async def start(self, run_id: str) -> GraphRun:
        run = GraphRun(id=run_id, graph_id="wf", status="running", step_statuses={"fix": "pending"})
        self.repo.runs[run_id] = run
        self.runners[run_id] = self.runner(run)
        await stream_graph_to_pause(self.runners[run_id], run, self.repo, {"request": "go"})
        return run

    async def resume(self, run_id: str) -> bool:
        run = await self.repo.claim_quota_resume(run_id)
        if run is None:
            return False
        asyncio.get_running_loop().create_task(stream_graph_to_pause(self.runners[run_id], run, self.repo, None))
        return True

    async def status(self, run_id: str) -> str | None:
        run = self.repo.runs.get(run_id)
        return run.status if run is not None else None

    async def settle(self) -> None:
        for _ in range(20):
            await asyncio.sleep(0)


async def _no_agent(agent_id: str) -> None:
    return None


@pytest.fixture(autouse=True)
def _reset_queue():
    yield
    set_quota_queue(None)


@contextmanager
def _agent(*outcomes: Any, calls: list):
    queue = list(outcomes)

    async def _execute(step, state, *args, **kwargs):
        calls.append({"run_id": args[1] if len(args) > 1 else None, "task_text": kwargs.get("task_text"), "state": state})
        out = queue.pop(0)
        if isinstance(out, Exception):
            raise out
        return out

    with patch("app.steps.agent_executor.execute_agent_step", new=_execute), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        yield


async def test_by_default_a_usage_limit_fails_the_run_and_locks_the_runtime(clock):
    world = World(fail_on_quota=True)
    calls: list = []
    with _agent(RuntimeError(LIMIT), calls=calls):
        run = await world.start("r1")
    assert run.status == "failed"
    assert "fail_on_quota" in run.state["error"] and KEY in run.state["error"]
    lock = await world.queue.store.get(KEY)
    assert lock is not None and lock.locked_until == RESUME and lock.queue == [] and lock.active is None

    # The next run reaching the locked runtime fails at once: the agent is not asked.
    with _agent(calls=calls):
        second = await world.start("r2")
    assert second.status == "failed" and "is out of quota" in second.state["error"]
    assert len(calls) == 1


async def test_an_account_out_of_credits_fails_too():
    world = World(fail_on_quota=True)
    with _agent(RuntimeError("Your credit balance is too low to access the Anthropic API."), calls=[]):
        run = await world.start("r1")
    assert run.status == "failed" and "credit balance is too low" in run.state["error"]


async def test_with_fail_on_quota_off_the_run_parks_and_holds_nothing(clock):
    world = World(fail_on_quota=False, user_template="fix the bug")
    calls: list = []
    with _agent(RuntimeError(LIMIT), calls=calls):
        run = await world.start("r1")
    assert run.status == "waiting_quota"
    assert run.current_step == "fix" and run.step_statuses["fix"] == "waiting_quota"
    assert run.pause is not None and run.pause.key == KEY and run.pause.resume_at == RESUME and run.pause.waits == 1
    lock = await world.queue.store.get(KEY)
    assert [e.run_id for e in lock.queue] == ["r1"] and lock.locked_until == RESUME
    # Nothing keeps running for it.
    assert [t for t in asyncio.all_tasks() if t is not asyncio.current_task()] == []

    # Not due yet: the queue does nothing.
    await world.queue.tick()
    assert run.status == "waiting_quota"

    clock.t = RESUME
    with _agent({"fix_out": "fixed"}, calls=calls):
        await world.queue.tick()
        await world.settle()
    assert run.status == "completed" and run.state["fix_out"] == "fixed" and run.pause is None
    assert ul.RESUME_NOTE in calls[-1]["task_text"] and calls[-1]["task_text"].startswith("fix the bug")
    assert await world.queue.store.get(KEY) is None


async def test_runs_reaching_a_locked_runtime_queue_and_resume_one_by_one_in_order(clock):
    world = World(fail_on_quota=False)
    calls: list = []
    with _agent(RuntimeError(LIMIT), calls=calls):
        first = await world.start("r1")
    with _agent(calls=calls):
        second = await world.start("r2")
        third = await world.start("r3")
    # Later runs did not ask the agent: they queued behind the lock.
    assert len(calls) == 1
    assert [r.status for r in (first, second, third)] == ["waiting_quota"] * 3
    lock = await world.queue.store.get(KEY)
    assert [e.run_id for e in lock.queue] == ["r1", "r2", "r3"]

    clock.t = RESUME
    gate = asyncio.Event()
    order: list[str] = []

    async def _execute(step, state, *args, **kwargs):
        run_id = args[1]
        order.append(run_id)
        if run_id == "r1":
            await gate.wait()  # the first run's step takes a while
        return {"fix_out": run_id}

    with patch("app.steps.agent_executor.execute_agent_step", new=_execute), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        await world.queue.tick()
        await world.settle()
        # Only the head runs; the others wait until its step is over.
        assert order == ["r1"] and second.status == "waiting_quota" and third.status == "waiting_quota"
        lock = await world.queue.store.get(KEY)
        assert lock.active.run_id == "r1" and [e.run_id for e in lock.queue] == ["r2", "r3"]
        gate.set()
        await world.settle()
        await world.settle()
    assert order == ["r1", "r2", "r3"]
    assert [r.status for r in (first, second, third)] == ["completed"] * 3
    assert await world.queue.store.get(KEY) is None


async def test_a_resumed_run_still_out_of_quota_goes_back_to_the_head(clock):
    world = World(fail_on_quota=False)
    with _agent(RuntimeError(LIMIT), calls=[]):
        first = await world.start("r1")
    with _agent(calls=[]):
        await world.start("r2")
    clock.t = RESUME
    still = "You've hit your usage limit. Try again in 2 hours."
    with _agent(RuntimeError(still), calls=[]):
        await world.queue.tick()
        await world.settle()
    assert first.status == "waiting_quota" and first.pause.waits == 2
    lock = await world.queue.store.get(KEY)
    assert lock.active is None and [e.run_id for e in lock.queue] == ["r1", "r2"]
    assert lock.locked_until == RESUME + timedelta(hours=2, seconds=120) and lock.probes == 1


async def test_credits_added_resume_the_queue_at_once(clock):
    world = World(fail_on_quota=False)
    with _agent(RuntimeError("insufficient_quota: You exceeded your current quota"), calls=[]):
        run = await world.start("r1")
    lock = await world.queue.store.get(KEY)
    assert lock.kind == "credits_exhausted" and lock.locked_until == NOW + timedelta(hours=1)
    with _agent({"fix_out": "ok"}, calls=[]):
        assert await world.queue.resume_now(KEY)
        await world.settle()
    assert run.status == "completed"
    assert not await world.queue.resume_now("agent:nobody")


async def test_a_run_terminated_while_queued_leaves_the_queue(clock):
    world = World(fail_on_quota=False)
    with _agent(RuntimeError(LIMIT), calls=[]):
        first = await world.start("r1")
    with _agent(calls=[]):
        second = await world.start("r2")
    first.status = "failed"  # terminated by a user
    clock.t = RESUME
    with _agent({"fix_out": "ok"}, calls=[]):
        await world.queue.tick()
        await world.settle()
    assert second.status == "completed"
    assert await world.queue.store.get(KEY) is None


async def test_ignore_errors_does_not_swallow_parking(clock):
    world = World(fail_on_quota=False, ignore_errors=True)
    with _agent(RuntimeError(LIMIT), calls=[]):
        run = await world.start("r1")
    assert run.status == "waiting_quota"


async def test_ignore_errors_makes_a_fail_on_quota_failure_soft(clock):
    world = World(fail_on_quota=True, ignore_errors=True)
    with _agent(RuntimeError(LIMIT), calls=[]):
        run = await world.start("r1")
    assert run.status == "completed"
    assert run.state["fix_out"]["ok"] is False and "fail_on_quota" in run.state["fix_out"]["error"]


async def test_an_ordinary_failure_releases_the_runtime_for_the_next_run(clock):
    world = World(fail_on_quota=False)
    with _agent(RuntimeError(LIMIT), calls=[]):
        first = await world.start("r1")
    with _agent(calls=[]):
        second = await world.start("r2")
    clock.t = RESUME
    with _agent(RuntimeError("the agent crashed"), {"fix_out": "ok"}, calls=[]):
        await world.queue.tick()
        await world.settle()
        await world.settle()
    assert first.status == "failed" and second.status == "completed"
    assert await world.queue.store.get(KEY) is None
