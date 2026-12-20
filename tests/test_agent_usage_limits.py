"""Static agent steps waiting out a runtime's usage limit (pause, persist, resume)."""

from __future__ import annotations

import asyncio
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from typing import Any
from unittest.mock import MagicMock, patch

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.domain.models.graph_run import GraphRun, RunPause
from app.infrastructure.orchestration import usage_limits as ul
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.tools.mcp_client import McpToolsProvider

NOW = datetime(2026, 12, 20, 16, 0, tzinfo=timezone.utc)
LIMIT = "Claude AI usage limit reached|" + str(int((NOW + timedelta(hours=1)).timestamp()))
RESUME = NOW + timedelta(hours=1, seconds=120)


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
        self.pauses: list[dict | None] = []

    async def get(self, run_id: str) -> GraphRun | None:
        return self.runs.get(run_id)

    async def update(self, run: GraphRun) -> None:
        self.runs[run.id] = run

    async def set_pause(self, run_id: str, pause: dict | None, epoch: int | None = None) -> None:
        self.pauses.append(pause)


def _runner(run: GraphRun, repo: Repo, **step: Any) -> YamlGraphRunner:
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    runner = YamlGraphRunner(
        {"id": "wf", "steps": [{"id": "fix", "type": "claude-agent", "agent_id": "coder", "output_key": "fix_out", **step}]},
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
    )
    runner._agent_backend = MagicMock()
    runner._current_run = run
    runner._current_run_repository = repo
    return runner


@contextmanager
def _agent(*outcomes: Any, calls: list):
    queue = list(outcomes)

    async def _execute(step, state, *args, **kwargs):
        calls.append({"step": step, "state": state, "task_text": kwargs.get("task_text"), "at": ul.clock().now()})
        out = queue.pop(0)
        if isinstance(out, Exception):
            raise out
        return out

    with patch("app.steps.agent_executor.execute_agent_step", new=_execute), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        yield


async def _invoke(runner: YamlGraphRunner) -> dict[str, Any]:
    return await runner.graph.ainvoke({"request": "go"}, config={"configurable": {"thread_id": "t"}})


async def test_a_usage_limit_pauses_the_step_and_runs_it_again_after_the_reset(clock, caplog):
    run = GraphRun(id="r1", graph_id="wf", status="running")
    repo = Repo()
    calls: list = []
    runner = _runner(run, repo, user_template="fix the bug")
    with _agent(RuntimeError(LIMIT), {"fix_out": "fixed"}, calls=calls):
        with caplog.at_level("INFO"):
            state = await _invoke(runner)
    assert state["fix_out"] == "fixed" and not state.get("__failed_step__")
    assert len(calls) == 2
    assert calls[1]["at"] >= RESUME
    assert calls[0]["task_text"] == "fix the bug"
    assert calls[1]["task_text"].startswith("fix the bug") and ul.RESUME_NOTE in calls[1]["task_text"]
    # Persisted while waiting, cleared once the step ran.
    assert repo.pauses[0]["resume_at"] == RESUME and repo.pauses[0]["step_id"] == "fix"
    assert repo.pauses[-1] is None and run.pause is None
    # Not an error (Sentry takes ERROR records).
    assert not [r for r in caplog.records if r.levelname == "ERROR"]


async def test_a_paused_step_resumes_after_a_restart_without_running_the_agent_early(clock):
    """The pause is on the run: a step re-executed after a takeover waits only for what is left."""
    resume = NOW + timedelta(minutes=20)
    run = GraphRun(id="r1", graph_id="wf", status="running", pause=RunPause(
        step_id="fix", agent_id="coder", resume_at=resume, since=NOW - timedelta(hours=2),
    ))
    repo = Repo()
    calls: list = []
    runner = _runner(run, repo, input_mapping={"request": "request"})
    with _agent({"fix_out": "fixed"}, calls=calls):
        state = await _invoke(runner)
    assert state["fix_out"] == "fixed"
    assert len(calls) == 1 and calls[0]["at"] == resume
    assert calls[0]["state"]["usage_limit_resume_note"] == ul.RESUME_NOTE
    assert calls[0]["step"]["input_mapping"]["usage_limit_resume_note"] == "resume_note"
    assert run.pause is None


async def test_a_wait_past_the_max_fails_the_step_with_the_reason(clock, monkeypatch):
    monkeypatch.setattr(ul.UsageLimitPolicy, "from_settings", classmethod(lambda cls, s=None: cls(max_wait_s=600)))
    run = GraphRun(id="r1", graph_id="wf", status="running")
    calls: list = []
    runner = _runner(run, Repo())
    with _agent(RuntimeError(LIMIT), calls=calls):
        state = await _invoke(runner)
    assert state["__failed_step__"] == "fix"
    assert "USAGE_LIMIT_MAX_WAIT_SECONDS" in state["error"]
    assert len(calls) == 1


async def test_other_failures_fail_as_before(clock):
    run = GraphRun(id="r1", graph_id="wf", status="running")
    calls: list = []
    runner = _runner(run, Repo())
    with _agent(RuntimeError("pod crashed"), calls=calls):
        state = await _invoke(runner)
    assert state["__failed_step__"] == "fix" and state["error"] == "pod crashed"
    assert run.pause is None


async def test_the_run_api_shows_the_pause_while_running():
    from app.api.routes.workflows import _run_response

    pause = RunPause(step_id="fix", agent_id="coder", message="limit", resume_at=RESUME, since=NOW)
    body = await _run_response(GraphRun(id="r1", graph_id="wf", status="running", pause=pause))
    assert body["pending_reason"] == "usage_limit"
    assert body["resume_at"] == "2026-12-20T17:02:00Z"
    assert body["pause"]["step_id"] == "fix" and body["status"] == "running"
    # A stale pause of an ended run is not shown.
    body = await _run_response(GraphRun(id="r1", graph_id="wf", status="failed", pause=pause))
    assert body["pause"] is None and body["resume_at"] is None


async def test_the_run_api_shows_an_acp_step_parked_in_its_session():
    from app.api.routes.workflows import _run_response

    state = {"_quota_wait_fix": {"resume_at": "2026-12-20T17:02:00+00:00", "kind": "usage_limit",
                                 "message": "limit", "agent_id": "coder", "since": "2026-12-20T16:00:00+00:00"}}
    body = await _run_response(GraphRun(id="r1", graph_id="wf", status="running", state=state))
    assert body["pending_reason"] == "usage_limit" and body["resume_at"] == "2026-12-20T17:02:00+00:00"
    assert body["pause"]["step_id"] == "fix"
