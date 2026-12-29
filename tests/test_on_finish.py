"""Workflow-level ``on_finish`` steps: run once when a run ends, whatever the
outcome (completed, failed by an exception, halted after a failed step,
rejected), with ``run_status`` / ``run_error`` in state."""
from __future__ import annotations

from unittest.mock import MagicMock

import pytest

from app.domain.models.graph_run import GraphRun
from app.infrastructure.github import events as ev
from app.infrastructure.orchestration import on_finish
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner, stream_graph_to_pause
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.github_fakes import FakeClient, configured, pull

RELEASE = [
    {"id": "release_claim", "type": "github", "operation": "remove_labels", "labels": ["carrier-fixing"],
     "when": 'run_status != "completed" or not approved'},
    {"id": "explain", "type": "github", "operation": "comment",
     "text": "carrier stopped ({run_status}): {run_error}", "when": 'run_status != "completed"'},
]


class _Repo:
    def __init__(self) -> None:
        self.runs: dict[str, GraphRun] = {}

    async def update(self, run):
        self.runs[run.id] = run.model_copy(deep=True)

    async def get(self, run_id):
        return self.runs.get(run_id)


def _subject() -> dict:
    payload = {"action": "opened", "installation": {"id": 42}, "repository": {"full_name": "acme/api"},
               "pull_request": pull()}
    return ev.subjects("pull_request", payload, "d-1")[0]


async def _runner(steps, finish=RELEASE):
    integ, _, client = await configured(client=FakeClient())
    runner = YamlGraphRunner(
        {"id": "wf", "steps": [{"id": "trigger", "type": "github_trigger"}, *steps], "on_finish": finish},
        llm=MagicMock(), mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )
    runner._github = integ
    return runner, client


async def _go(runner):
    repo = _Repo()
    run = GraphRun(id="r1", graph_id="wf", status="running", step_statuses={s["id"]: "pending" for s in runner.steps})
    await stream_graph_to_pause(runner, run, repo, {"request": "go", "trigger_payload": _subject()})
    return repo.runs["r1"]


CLAIM = {"id": "claim", "type": "github", "operation": "add_labels", "labels": ["carrier-fixing"]}
APPROVE = {"id": "approve", "type": "python", "sandbox": False, "code": "output = True", "output_key": "approved"}


async def test_on_finish_runs_after_success_and_sees_the_outcome():
    runner, client = await _runner([CLAIM], finish=[
        *RELEASE, {"id": "always", "type": "github", "operation": "comment", "text": "done: {run_status}"},
    ])
    run = await _go(runner)
    assert run.status == "completed"
    # not approved -> the claim is released, but no failure comment
    assert client.unlabelled == [("acme/api", 7, "carrier-fixing")]
    assert [c[2] for c in client.comments] == ["done: completed"]
    record = run.state["_on_finish"]
    assert record["status"] == "completed"
    assert record["steps"] == {"release_claim": {"status": "finished"}, "explain": {"status": "skipped"},
                               "always": {"status": "finished"}}


async def test_on_finish_after_an_exception_fails_the_run():
    bad = {"id": "broken", "type": "github", "operation": "comment", "text": ""}
    runner, client = await _runner([CLAIM, bad])
    run = await _go(runner)
    assert run.status == "failed"
    assert client.unlabelled == [("acme/api", 7, "carrier-fixing")]
    assert len(client.comments) == 1
    assert client.comments[0][2].startswith("carrier stopped (failed): ")
    assert "comment needs a non-empty text" in client.comments[0][2]


async def test_on_finish_when_the_graph_halts_after_a_failed_step():
    # A soft failure on the last step: the graph ends, the run is failed by
    # fail_run_ending_on_failed_step, and on_finish still runs.
    halting = {"id": "halt", "type": "dynamic", "agent_pool": [{"agent_id": "coder"}]}  # no agent backend
    runner, client = await _runner([CLAIM, halting])
    run = await _go(runner)
    assert run.status == "failed"
    assert client.unlabelled == [("acme/api", 7, "carrier-fixing")]
    assert "carrier stopped (failed)" in client.comments[0][2]


async def test_approved_success_keeps_the_label_and_on_finish_runs_once():
    runner, client = await _runner([CLAIM, APPROVE])
    repo = _Repo()
    run = GraphRun(id="r1", graph_id="wf", status="running", step_statuses={s["id"]: "pending" for s in runner.steps})
    await stream_graph_to_pause(runner, run, repo, {"request": "go", "trigger_payload": _subject()})
    assert run.status == "completed" and run.state.get("approved") is True
    assert client.unlabelled == [] and client.comments == []
    assert await on_finish.run_on_finish(runner, run, repo) is None  # already done


async def test_a_failing_on_finish_step_does_not_stop_the_next():
    runner, client = await _runner([CLAIM], finish=[
        {"id": "boom", "type": "github", "operation": "comment", "text": ""},
        {"id": "after", "type": "github", "operation": "comment", "text": "still here"},
    ])
    run = await _go(runner)
    assert run.status == "completed"
    assert run.state["_on_finish"]["steps"]["boom"]["status"] == "failed"
    assert [c[2] for c in client.comments] == ["still here"]


async def test_deferred_finish_runs_with_the_final_status():
    runner, client = await _runner([CLAIM])
    repo = _Repo()
    run = GraphRun(id="r1", graph_id="wf", status="running", step_statuses={s["id"]: "pending" for s in runner.steps})
    with on_finish.deferred():
        await stream_graph_to_pause(runner, run, repo, {"request": "go", "trigger_payload": _subject()})
    assert "_on_finish" not in run.state and client.unlabelled == []
    run.status = "rejected"
    await on_finish.run_on_finish(runner, run, repo)
    assert client.unlabelled == [("acme/api", 7, "carrier-fixing")]
    assert client.comments[0][2].startswith("carrier stopped (rejected)")


async def test_not_terminal_or_no_steps_does_nothing():
    runner, _ = await _runner([CLAIM])
    run = GraphRun(id="r1", graph_id="wf", status="waiting_approval")
    assert await on_finish.run_on_finish(runner, run, _Repo()) is None


@pytest.mark.parametrize("finish, message", [
    ([{"id": "x", "type": "claude-agent", "agent_id": "a"}], "on_finish allows"),
    ([{"id": "claim", "type": "github", "operation": "comment", "text": "x"}], "used twice"),
    ([{"type": "github"}], "needs an id"),
    ({"id": "x"}, "must be a list"),
])
async def test_invalid_on_finish_is_refused_at_load(finish, message):
    with pytest.raises(ValueError, match=message):
        await _runner([CLAIM], finish=finish)


async def test_unknown_github_operation_in_on_finish_fails_at_load():
    with pytest.raises(ValueError, match="unknown github operation"):
        await _runner([CLAIM], finish=[{"id": "x", "type": "github", "operation": "nope"}])


def test_on_finish_is_stored_and_checked_like_steps():
    from app.domain.models.workflow_definition import WorkflowDefinition
    from app.infrastructure.auth.sandbox_guard import _steps_of

    unsandboxed = {"id": "cleanup", "type": "python", "sandbox": False, "code": "output = 1"}
    defn = WorkflowDefinition(id="wf", steps=[{"id": "a", "type": "github_trigger"}], on_finish=[unsandboxed])
    raw = defn.to_raw_dict()
    assert raw["on_finish"] == [unsandboxed]
    # the unsandboxed-python gate sees on_finish steps too
    assert unsandboxed in list(_steps_of(defn))
    assert "on_finish" not in WorkflowDefinition(id="wf2").to_raw_dict()
