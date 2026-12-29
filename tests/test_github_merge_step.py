"""The ``github`` step's ``operation: merge``: a workflow merges a pull request
it made green (majors included), under the auto-merge policy's other guards."""
from __future__ import annotations

from unittest.mock import MagicMock

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.application.github_events import merge_when_green
from app.infrastructure.github.policy import AutoMergePolicy, GitHubPolicy, checks_state
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.github_fakes import GREEN, FakeClient, configured, pull

POLICY = GitHubPolicy(auto_merge=AutoMergePolicy(base_branches=["staging"], authors=["dependabot[bot]"]))
MAJOR = "Bump django from 4.2 to 5.0"
PENDING = [{"name": "cloud-build", "status": "in_progress", "conclusion": None}]
RED = [{"name": "cloud-build", "status": "completed", "conclusion": "failure"}]


class _Clock:
    def __init__(self) -> None:
        self.now = 0.0
        self.slept: list[float] = []

    def __call__(self) -> float:
        return self.now

    async def sleep(self, seconds: float) -> None:
        self.slept.append(seconds)
        self.now += seconds


def test_checks_state():
    assert checks_state(GREEN, {"total_count": 0}) == ("green", None)
    assert checks_state([], {"total_count": 0})[0] == "pending"
    assert checks_state(PENDING, {"total_count": 0})[0] == "pending"
    assert checks_state(RED + PENDING, {"total_count": 0})[0] == "red"
    assert checks_state(GREEN, {"state": "failure", "total_count": 1})[0] == "red"
    assert checks_state(GREEN, {"state": "pending", "total_count": 1})[0] == "pending"


async def test_merges_a_green_major_update_with_the_head_pinned():
    client = FakeClient(prs={("acme/api", 7): pull(title=MAJOR)})
    out = await merge_when_green(client, "acme/api", 7, POLICY)
    assert out["merged"] is True and client.merged == [("acme/api", 7, "abc123", "squash")]


async def test_waits_for_pending_checks_then_merges():
    client = FakeClient(check_runs={"abc123": list(PENDING)})
    clock = _Clock()

    async def sleep(seconds: float) -> None:
        await clock.sleep(seconds)
        if clock.now >= 60:
            client.check_runs["abc123"] = list(GREEN)

    out = await merge_when_green(client, "acme/api", 7, POLICY, poll_seconds=30, sleep=sleep, clock=clock)
    assert out["merged"] is True and clock.slept == [30, 30]


async def test_red_stops_at_once_and_pending_times_out():
    client = FakeClient(check_runs={"abc123": list(RED)})
    clock = _Clock()
    out = await merge_when_green(client, "acme/api", 7, POLICY, sleep=clock.sleep, clock=clock)
    assert out["merged"] is False and "failure" in out["reason"] and clock.slept == []

    client = FakeClient(check_runs={})
    out = await merge_when_green(client, "acme/api", 7, POLICY, wait_seconds=90, sleep=clock.sleep, clock=clock)
    assert out["merged"] is False and "not green after 90 s" in out["reason"] and not client.merged


@pytest.mark.parametrize("pr, reason", [
    (pull(base="main"), "never allowed"),
    (pull(base="develop"), "not in the auto-merge allowlist"),
    (pull(author="mallory"), "author 'mallory'"),
    (pull(draft=True), "draft"),
    (pull(state="closed"), "not open"),
    (pull(mergeable=False), "not mergeable"),
])
async def test_the_auto_merge_guards_still_apply(pr, reason):
    client = FakeClient(prs={("acme/api", 7): pr})
    out = await merge_when_green(client, "acme/api", 7, POLICY)
    assert out["merged"] is False and reason in out["reason"] and not client.merged


def _runner(step):
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    return YamlGraphRunner(
        {"id": "wf", "steps": [{"id": "trigger", "type": "github_trigger"}, step]},
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )


async def test_github_step_merge():
    client = FakeClient(prs={("acme/api", 7): pull(title=MAJOR)})
    integ, _, _ = await configured(client=client)
    await integ.save_policy({"auto_merge": POLICY.auto_merge.model_dump()}, actor=None)
    step = {"id": "m", "type": "github", "operation": "merge", "repo": "acme/api", "number": "7",
            "wait_seconds": "0", "merge_method": "merge"}
    runner = _runner(step)
    runner._github = integ
    out = await runner._github_node(step)({})
    assert out["m"]["ok"] and out["m"]["result"]["merged"] is True
    assert client.merged == [("acme/api", 7, "abc123", "merge")]

    client.prs[("acme/api", 7)] = pull(base="main")
    with pytest.raises(ValueError, match="not merged: merging into 'main' is never allowed"):
        await runner._github_node(step)({})
    soft = await runner._github_node({**step, "ignore_errors": True})({})
    assert soft["m"]["ok"] is False
    with pytest.raises(ValueError, match="merge_method"):
        await runner._github_node({**step, "merge_method": "octopus"})({})


async def test_an_already_merged_pull_request_counts_as_merged():
    """A merge step re-run after a restart finds its own merge done: success,
    not a failure that labels and escalates a merged pull request."""
    merged = {**pull(title=MAJOR, state="closed"), "merged": True}
    client = FakeClient(prs={("acme/api", 7): merged})
    out = await merge_when_green(client, "acme/api", 7, POLICY)
    assert out["merged"] is True and out["already_merged"] is True and not client.merged
