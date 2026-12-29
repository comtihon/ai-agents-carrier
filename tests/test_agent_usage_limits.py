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


class Recording:
    """An agent whose steps block until released, noting the order they start in."""

    def __init__(self) -> None:
        self.order: list[str] = []
        self.gates: dict[str, asyncio.Event] = {}
        self.outcomes: dict[str, list[Any]] = {}

    async def __call__(self, step, state, *args, **kwargs):
        run_id = args[1]
        self.order.append(run_id)
        queued = self.outcomes.get(run_id) or []
        if queued:
            out = queued.pop(0)
            if isinstance(out, Exception):
                raise out
        gate = self.gates.get(run_id)
        if gate is not None:
            await gate.wait()
        return {"fix_out": run_id}

    @contextmanager
    def patched(self):
        with patch("app.steps.agent_executor.execute_agent_step", new=self), \
                patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
            yield


async def _three_parked(world: World, limit: str = LIMIT) -> tuple[GraphRun, GraphRun, GraphRun]:
    calls: list = []
    with _agent(RuntimeError(limit), calls=calls):
        first = await world.start("r1")
    with _agent(calls=calls):
        second = await world.start("r2")
        third = await world.start("r3")
    # Later runs did not ask the agent: they queued behind the lock.
    assert len(calls) == 1
    assert [r.status for r in (first, second, third)] == ["waiting_quota"] * 3
    lock = await world.queue.store.get(KEY)
    assert [e.run_id for e in lock.queue] == ["r1", "r2", "r3"]
    return first, second, third


async def test_at_the_reset_every_queued_run_is_released_at_once_in_order(clock):
    world = World(fail_on_quota=False)
    runs = await _three_parked(world)
    clock.t = RESUME
    agent = Recording()
    agent.gates["r1"] = asyncio.Event()  # the first one's step takes a while
    with agent.patched():
        await world.queue.tick()
        await world.settle()
        # Not one by one: all started, first come first served; the runtime's
        # concurrency limit (none here) is what would hold some back.
        assert agent.order == ["r1", "r2", "r3"]
        assert [r.status for r in runs] == ["running", "completed", "completed"]
        assert await world.queue.store.get(KEY) is None
        agent.gates["r1"].set()
        await world.settle()
    assert [r.status for r in runs] == ["completed"] * 3


async def test_without_a_reset_time_one_run_probes_then_the_rest_follow(clock):
    world = World(fail_on_quota=False)
    credits = "insufficient_quota: You exceeded your current quota"
    runs = await _three_parked(world, credits)
    clock.t = NOW + timedelta(hours=1)
    agent = Recording()
    agent.gates["r1"] = asyncio.Event()
    with agent.patched():
        await world.queue.tick()
        await world.settle()
        # Not known whether the credits are back: only the head goes.
        assert agent.order == ["r1"]
        lock = await world.queue.store.get(KEY)
        assert lock.active.run_id == "r1" and [e.run_id for e in lock.queue] == ["r2", "r3"]
        agent.gates["r1"].set()
        await world.settle()
        await world.settle()
    # It got through: the rest were released together.
    assert agent.order == ["r1", "r2", "r3"]
    assert [r.status for r in runs] == ["completed"] * 3
    assert await world.queue.store.get(KEY) is None


async def test_a_released_run_out_of_quota_again_keeps_its_place(clock):
    world = World(fail_on_quota=False)
    runs = await _three_parked(world)
    clock.t = RESUME
    still = RuntimeError("You've hit your usage limit. Try again in 2 hours.")
    agent = Recording()
    # r3 starts first this time and hits the limit first; r1 and r2 after it.
    agent.outcomes = {"r1": [still], "r2": [still], "r3": [still]}
    with agent.patched():
        await world.queue.tick()
        await world.settle()
    assert [r.status for r in runs] == ["waiting_quota"] * 3
    assert runs[0].pause.waits == 2
    lock = await world.queue.store.get(KEY)
    # Back in the order they first waited in, whoever hit the limit first.
    assert [e.run_id for e in lock.queue] == ["r1", "r2", "r3"]
    assert lock.locked_until == RESUME + timedelta(hours=2, seconds=120)


async def test_released_runs_queue_for_a_limited_runtime_by_when_they_first_waited(clock):
    from app.application.concurrency import ConcurrencySlot, queue_since
    from app.infrastructure.persistence.concurrency_backend import InMemoryConcurrencyBackend

    backend = InMemoryConcurrencyBackend()
    holder = ConcurrencySlot("runner:gmk:codex", 1, {"id": "h", "run_id": "h"}, backend=backend, poll_s=0.01)
    await holder.acquire()
    early, late = NOW - timedelta(hours=3), NOW - timedelta(hours=1)
    tasks = []
    # The run that waited longer gets here last, and still queues first.
    for entry_id, since in (("late", late), ("early", early)):
        token = queue_since.set(since)
        slot = ConcurrencySlot("runner:gmk:codex", 1, {"id": entry_id, "run_id": entry_id}, backend=backend, poll_s=0.01)
        tasks.append(asyncio.create_task(slot.acquire()))
        queue_since.reset(token)
        await asyncio.sleep(0.02)
    [row] = await backend.list_keys(datetime.now(timezone.utc))
    assert [q["id"] for q in row["queue"]] == ["early", "late"]
    await holder.release()
    for t in tasks:
        t.cancel()
    await asyncio.gather(*tasks, return_exceptions=True)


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


async def test_a_probe_that_fails_for_another_reason_does_not_release_the_queue(clock):
    world = World(fail_on_quota=False)
    runs = await _three_parked(world, "insufficient_quota: You exceeded your current quota")
    clock.t = NOW + timedelta(hours=1)
    agent = Recording()
    agent.outcomes = {"r1": [RuntimeError("the agent crashed")]}
    agent.gates["r2"] = asyncio.Event()
    with agent.patched():
        await world.queue.tick()
        await world.settle()
        # r1 failed, but that says nothing about the credits: the next one probes, alone.
        assert runs[0].status == "failed"
        assert agent.order == ["r1", "r2"]
        lock = await world.queue.store.get(KEY)
        assert not lock.confirmed and lock.active.run_id == "r2" and [e.run_id for e in lock.queue] == ["r3"]
        # r2 got through: now the rest follow.
        agent.gates["r2"].set()
        await world.settle()
        await world.settle()
    assert agent.order == ["r1", "r2", "r3"] and runs[2].status == "completed"


async def test_runs_that_could_not_be_resumed_keep_their_place():
    resumed: list[str] = []

    async def resume(run_id: str) -> bool:
        if run_id == "r2":
            raise RuntimeError("store down")
        resumed.append(run_id)
        return True

    statuses = {"r1": "waiting_quota", "r2": "waiting_quota", "r3": "waiting_quota"}

    async def status(run_id: str) -> str:
        if run_id == "r3":
            raise RuntimeError("store down")
        return statuses[run_id]

    queue = QuotaQueue(InMemoryQuotaLockStore(), resume=resume, run_status=status)
    now = datetime.now(timezone.utc)
    await queue.store.lock(KEY, locked_until=now - timedelta(seconds=1), kind="usage_limit", message="m",
                           resets_at=now - timedelta(minutes=1))
    for i, run_id in enumerate(("r1", "r2", "r3")):
        await queue.store.enqueue(KEY, run_id, "fix", now - timedelta(minutes=10 - i))
    await queue.tick()
    assert resumed == ["r1"]
    lock = await queue.store.get(KEY)
    # Not lost: r2 (resume failed) and r3 (status unknown) wait for the next tick, in order.
    assert [e.run_id for e in lock.queue] == ["r2", "r3"]
    assert lock.queue[0].enqueued_at == now - timedelta(minutes=9)


async def test_a_run_whose_resume_keeps_failing_moves_to_the_end():
    from app.application.quota_queue import MAX_RESUME_FAILURES

    async def resume(run_id: str) -> bool:
        return run_id != "r1"  # r1 cannot be resumed

    async def status(run_id: str) -> str:
        return "waiting_quota"

    queue = QuotaQueue(InMemoryQuotaLockStore(), resume=resume, run_status=status)
    now = datetime.now(timezone.utc)
    await queue.store.lock(KEY, locked_until=now - timedelta(seconds=1), kind="credits_exhausted", message="m",
                           resets_at=None)
    await queue.store.enqueue(KEY, "r1", "fix", now - timedelta(minutes=10))
    await queue.store.enqueue(KEY, "r2", "fix", now - timedelta(minutes=5))
    for _ in range(MAX_RESUME_FAILURES - 1):
        await queue.tick()
        lock = await queue.store.get(KEY)
        assert lock.active is None and [e.run_id for e in lock.queue] == ["r1", "r2"]  # keeps its place
    await queue.tick()
    lock = await queue.store.get(KEY)
    assert [e.run_id for e in lock.queue] == ["r2", "r1"]  # given up on for now: to the end
    await queue.tick()
    assert (await queue.store.get(KEY)).active.run_id == "r2"


async def test_in_memory_ties_sort_by_run_id_like_mongo():
    store = InMemoryQuotaLockStore()
    same = datetime.now(timezone.utc)
    await store.enqueue(KEY, "rb", "a", same)
    await store.enqueue(KEY, "ra", "a", same)
    assert [e.run_id for e in (await store.get(KEY)).queue] == ["ra", "rb"]


async def test_a_probe_waiting_for_a_human_lets_the_others_go(clock):
    world = World(fail_on_quota=False)
    runs = await _three_parked(world, "insufficient_quota: You exceeded your current quota")
    clock.t = NOW + timedelta(hours=1)
    human = asyncio.Event()
    order: list[str] = []

    async def execute(step, state, *args, **kwargs):
        run_id = args[1]
        order.append(run_id)
        if run_id == "r1":
            await ul.notify_runtime_answered()  # the agent asks a human: it got through
            await human.wait()
        return {"fix_out": run_id}

    with patch("app.steps.agent_executor.execute_agent_step", new=execute), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        await world.queue.tick()
        await world.settle()
        await world.settle()
        # r1 still waits for its answer, but the credits are back: r2 and r3 went.
        assert order == ["r1", "r2", "r3"]
        assert [r.status for r in runs] == ["running", "completed", "completed"]
        human.set()
        await world.settle()
    assert runs[0].status == "completed"
