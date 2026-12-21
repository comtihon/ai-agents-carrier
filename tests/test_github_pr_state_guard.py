"""PR state guard: skip closed / merged PRs at trigger time, before the fix
step, and when a quota-parked run is resumed.

Each check point has its own test.  The fakes mirror the patterns in
tests/github_fakes.py so the tests stay self-contained.
"""
from __future__ import annotations

from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from app.infrastructure.orchestration.yaml_graph import PrClosedError


# ─── helpers ──────────────────────────────────────────────────────────────────


def _pull(*, state: str = "open", merged: bool = False) -> dict[str, Any]:
    return {"number": 7, "state": state, "merged": merged, "title": "bump x"}


class FakeGitHub:
    """Minimal stand-in for the GitHub integration."""

    def __init__(self, pr: dict[str, Any]) -> None:
        self._pr = pr
        self._last_get_pull_args: tuple | None = None

    async def client_for(self, installation_id: str | None, repos: list[str]):
        outer = self

        async def _get_pull(repo: str, number: int) -> dict[str, Any]:
            outer._last_get_pull_args = (repo, number)
            return dict(outer._pr)

        client = MagicMock()
        client.get_pull = _get_pull
        return client


# ─── github_trigger node ─────────────────────────────────────────────────────


def _make_runner(github: FakeGitHub | None, steps: list[dict] | None = None) -> Any:
    """A minimal YamlGraphRunner-like object with only what the trigger node needs."""
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner  # import to get the class

    runner = MagicMock(spec=YamlGraphRunner)
    runner._github = github
    runner._steps = steps or [{"id": "trigger", "type": "github_trigger"}]
    runner.id = "wf-test"
    return runner


def _build_trigger_node(github: Any, skip_if_pr_closed: bool = True):
    """Build the coroutine returned by _github_trigger_node."""
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    # Instantiate just enough of a runner to call _github_trigger_node.
    runner = object.__new__(YamlGraphRunner)
    runner._github = github  # type: ignore[attr-defined]
    runner._steps = [{"id": "trigger", "type": "github_trigger"}]  # type: ignore[attr-defined]
    runner.id = "wf-test"  # type: ignore[attr-defined]
    runner._render = lambda tmpl, state: tmpl  # type: ignore[attr-defined]
    return runner._github_trigger_node(
        {"id": "trigger", "type": "github_trigger", "skip_if_pr_closed": skip_if_pr_closed}
    )


async def test_trigger_open_pr_passes_through():
    github = FakeGitHub(_pull(state="open", merged=False))
    node = _build_trigger_node(github)
    state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"},
    }
    result = await node(state)
    assert result["github_event"]["pr_number"] == 7


async def test_trigger_merged_pr_raises_pr_closed_error():
    github = FakeGitHub(_pull(state="closed", merged=True))
    node = _build_trigger_node(github)
    state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"},
    }
    with pytest.raises(PrClosedError, match="merged"):
        await node(state)


async def test_trigger_closed_pr_raises_pr_closed_error():
    github = FakeGitHub(_pull(state="closed", merged=False))
    node = _build_trigger_node(github)
    state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"},
    }
    with pytest.raises(PrClosedError, match="closed"):
        await node(state)


async def test_trigger_no_pr_number_skips_check():
    """A non-PR event (branch push, etc.) passes through without a GitHub call."""

    class _TrackingGitHub:
        def __init__(self) -> None:
            self.get_pull_calls: list = []

        async def client_for(self, installation_id, repos):
            outer = self

            async def _get_pull(repo, number):
                outer.get_pull_calls.append((repo, number))
                return _pull()

            client = MagicMock()
            client.get_pull = _get_pull
            return client

    github = _TrackingGitHub()
    node = _build_trigger_node(github)  # type: ignore[arg-type]
    state = {"trigger_payload": {"repo": "acme/api", "branch": "main"}}
    result = await node(state)
    assert github.get_pull_calls == [], "get_pull must not be called without pr_number"
    assert result["github_event"]["repo"] == "acme/api"


async def test_trigger_github_api_error_does_not_block_run():
    """If the PR-state call fails (e.g. 403), the run continues rather than failing."""
    from app.infrastructure.github.client import GitHubApiError

    github = FakeGitHub(_pull())
    # Override client_for to raise
    github.client_for = AsyncMock(side_effect=GitHubApiError("forbidden", 403))  # type: ignore[method-assign]

    node = _build_trigger_node(github)
    state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"},
    }
    # Should not raise — just warns and continues.
    result = await node(state)
    assert result["github_event"]["pr_number"] == 7


# ─── github step: check_pr_open operation ────────────────────────────────────


def _build_github_node(github: FakeGitHub | None, operation: str = "check_pr_open"):
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    runner = object.__new__(YamlGraphRunner)
    runner._github = github  # type: ignore[attr-defined]
    runner._steps = [{"id": "trigger", "type": "github_trigger"}]  # type: ignore[attr-defined]
    runner.id = "wf-test"  # type: ignore[attr-defined]
    runner._render = lambda tmpl, state: tmpl  # type: ignore[attr-defined]
    runner._github_merge = AsyncMock()  # type: ignore[attr-defined]
    return runner._github_node({"id": "check", "type": "github", "operation": operation})


async def test_check_pr_open_passes_for_open_pr():
    github = FakeGitHub(_pull(state="open", merged=False))
    node = _build_github_node(github)
    state = {"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}}
    result = await node(state)
    assert result["check"]["ok"] is True
    assert result["check"]["result"]["state"] == "open"


async def test_check_pr_open_raises_for_merged_pr():
    github = FakeGitHub(_pull(state="closed", merged=True))
    node = _build_github_node(github)
    state = {"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}}
    with pytest.raises(PrClosedError, match="merged"):
        await node(state)


async def test_check_pr_open_ignore_errors_does_not_suppress_pr_closed():
    """ignore_errors must NOT swallow PrClosedError — the run should still end."""
    github = FakeGitHub(_pull(state="closed", merged=True))
    runner = object.__new__(__import__(
        "app.infrastructure.orchestration.yaml_graph", fromlist=["YamlGraphRunner"]
    ).YamlGraphRunner)
    runner._github = github  # type: ignore[attr-defined]
    runner._steps = [{"id": "trigger", "type": "github_trigger"}]  # type: ignore[attr-defined]
    runner.id = "wf-test"  # type: ignore[attr-defined]
    runner._render = lambda t, s: t  # type: ignore[attr-defined]
    runner._github_merge = AsyncMock()  # type: ignore[attr-defined]
    node = runner._github_node(
        {"id": "check", "type": "github", "operation": "check_pr_open", "ignore_errors": True}
    )
    state = {"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}}
    with pytest.raises(PrClosedError):
        await node(state)


# ─── quota resume: closed PR cancels the run ─────────────────────────────────


async def test_quota_resume_proceeds_for_open_pr():
    """An open PR is not cancelled; the run resumes normally (falls through to normal resume path)."""
    from app.domain.models.graph_run import GraphRun

    _github2 = FakeGitHub(_pull(state="open", merged=False))
    _run_repo2 = AsyncMock()

    class _Container2:
        github = _github2
        run_repository = _run_repo2
        settings = MagicMock(base_url=None)
        live_runners: dict = {}
        from app.core.container import ApplicationContainer as _AC
        _pr_closed_reason = _AC._pr_closed_reason
        _pr_guard_opted_out = _AC._pr_guard_opted_out
        _trigger_pr = staticmethod(_AC._trigger_pr)

        def runner_for_run(self, r):
            return None  # simulates missing runner → failed path

        def _spawn_background(self, coro):
            pass

    run = GraphRun(id="r2", graph_id="wf", status="waiting_quota")
    run.state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": "7", "installation_id": "42"},
    }

    _run_repo2.claim_quota_resume = AsyncMock(return_value=run)
    _run_repo2.update = AsyncMock()

    container = _Container2()
    from app.core.container import ApplicationContainer
    result = await ApplicationContainer._resume_quota_run(container, "r2")  # type: ignore[arg-type]

    # run.status becomes "failed" because runner is None, but it was NOT cancelled
    # by the PR-state check — that check passed.
    assert run.status == "failed"
    assert "merged" not in (run.state or {}).get("error", "")
    # get_pull must have been called to verify the PR is still open
    assert _github2._last_get_pull_args is not None, "get_pull must be called for open PR check"


# ─── action=closed event skips the guard ─────────────────────────────────────


async def test_trigger_action_closed_skips_guard():
    """When the GitHub event action is 'closed' the guard is not invoked.

    A workflow may legitimately react to a PR-close event (e.g. cleanup),
    so the trigger node must not cancel such runs.
    """

    class _TrackingGitHub2:
        def __init__(self) -> None:
            self.get_pull_calls: list = []

        async def client_for(self, installation_id, repos):
            outer = self

            async def _get_pull(repo, number):
                outer.get_pull_calls.append((repo, number))
                return _pull(state="closed", merged=True)

            client = MagicMock()
            client.get_pull = _get_pull
            return client

    github = _TrackingGitHub2()
    node = _build_trigger_node(github)  # type: ignore[arg-type]
    # action="closed" means the event reports a PR was closed — guard should skip
    state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42", "action": "closed"},
    }
    result = await node(state)
    # Must NOT raise PrClosedError and must NOT have called get_pull
    assert github.get_pull_calls == [], "guard must skip for action=closed"
    assert result["github_event"]["pr_number"] == 7


async def test_trigger_skip_if_pr_closed_false_opts_out():
    """skip_if_pr_closed: false on the trigger step disables the guard entirely."""
    github = FakeGitHub(_pull(state="closed", merged=True))

    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    runner = object.__new__(YamlGraphRunner)
    runner._github = github  # type: ignore[attr-defined]
    runner._steps = [{"id": "trigger", "type": "github_trigger"}]  # type: ignore[attr-defined]
    runner.id = "wf-test"  # type: ignore[attr-defined]
    runner._render = lambda tmpl, state: tmpl  # type: ignore[attr-defined]
    # opt out of the guard
    node = runner._github_trigger_node(
        {"id": "trigger", "type": "github_trigger", "skip_if_pr_closed": False}
    )
    state = {"trigger_payload": {"repo": "acme/api", "pr_number": 7, "installation_id": "42"}}
    # Even though the PR is closed/merged, should NOT raise
    result = await node(state)
    assert result["github_event"]["pr_number"] == 7
    # get_pull must not have been called (guard disabled)
    assert github._last_get_pull_args is None


# ─── _cancel_child_runs: uses close_job_run when available ───────────────────


async def test_cancel_child_runs_uses_close_job_run():
    """_cancel_child_runs calls close_job_run + cleanup_run_agents for each child."""
    from unittest.mock import AsyncMock, MagicMock, patch
    from app.infrastructure.orchestration.yaml_graph import _cancel_child_runs

    class _FakeCandidate:
        def __init__(self, run_id: str) -> None:
            self.id = run_id

    run = MagicMock()
    run.id = "parent-1"

    run_repo = AsyncMock()
    run_repo.list_open_job_runs = AsyncMock(return_value=[_FakeCandidate("child-1"), _FakeCandidate("child-2")])
    run_repo.close_job_run = AsyncMock(return_value=True)

    with patch("app.services.agent_cleanup.cleanup_run_agents", new_callable=AsyncMock) as mock_cleanup:
        await _cancel_child_runs(run, run_repo)

    # close_job_run must have been called for each child (atomic owner fence)
    assert run_repo.close_job_run.call_count == 2
    called_ids = {call.args[0] for call in run_repo.close_job_run.call_args_list}
    assert called_ids == {"child-1", "child-2"}
    # cleanup_run_agents must also have been called per child
    assert mock_cleanup.call_count == 2


async def test_cancel_child_runs_fallback_when_no_close_job_run():
    """_cancel_child_runs falls back to update() when close_job_run is absent."""
    from unittest.mock import AsyncMock, MagicMock, patch
    from app.infrastructure.orchestration.yaml_graph import _cancel_child_runs

    class _FakeCandidate:
        def __init__(self, run_id: str) -> None:
            self.id = run_id

    run = MagicMock()
    run.id = "parent-2"

    child_run = MagicMock()
    child_run.status = "running"
    child_run.state = {}
    child_run.touch = MagicMock()

    update_calls: list = []
    get_calls: list = []

    # Use a plain class — no close_job_run attribute → triggers fallback path.
    class _PlainRepo:
        async def list_open_job_runs(self, parent_run_id=None, limit=200):
            return [_FakeCandidate("child-3")]

        async def get(self, run_id):
            get_calls.append(run_id)
            return child_run

        async def update(self, r):
            update_calls.append(r)

    with patch("app.services.agent_cleanup.cleanup_run_agents", new_callable=AsyncMock):
        await _cancel_child_runs(run, _PlainRepo())

    assert len(update_calls) == 1, "update must be called once via fallback"
    assert child_run.status == "cancelled"


# ─── on_finish: comment suppressed when _pr_closed_cancel is set ─────────────


async def test_on_finish_skips_comment_when_pr_closed_cancel():
    """run_on_finish auto-skips github comment steps when _pr_closed_cancel is set."""
    from app.infrastructure.orchestration.on_finish import run_on_finish

    comment_called = False
    remove_label_called = False

    async def _comment_node(state):
        nonlocal comment_called
        comment_called = True
        return {}

    async def _remove_label_node(state):
        nonlocal remove_label_called
        remove_label_called = True
        return {}

    runner = MagicMock()
    runner.on_finish_steps = [
        {"id": "explain", "type": "github", "operation": "comment"},
        {"id": "release_claim", "type": "github", "operation": "remove_labels"},
    ]
    runner.id = "wf-test"

    def _on_finish_node(step):
        if step["operation"] == "comment":
            return _comment_node
        return _remove_label_node

    runner.on_finish_node = _on_finish_node

    run = MagicMock()
    run.id = "r-pr-closed"
    run.status = "cancelled"
    run.state = {"_pr_closed_cancel": True, "error": "PR merged"}

    run_repo = AsyncMock()

    await run_on_finish(runner, run, run_repo)

    assert not comment_called, "comment step must be skipped when _pr_closed_cancel is set"
    assert remove_label_called, "remove_labels step must still run"


async def test_on_finish_comment_runs_without_pr_closed_cancel():
    """run_on_finish runs github comment steps normally when _pr_closed_cancel is absent."""
    from app.infrastructure.orchestration.on_finish import run_on_finish

    comment_called = False

    async def _comment_node(state):
        nonlocal comment_called
        comment_called = True
        return {}

    runner = MagicMock()
    runner.on_finish_steps = [
        {"id": "explain", "type": "github", "operation": "comment"},
    ]
    runner.id = "wf-test"
    runner.on_finish_node = lambda step: _comment_node

    run = MagicMock()
    run.id = "r-normal"
    run.status = "failed"
    run.state = {"error": "something failed"}  # no _pr_closed_cancel

    run_repo = AsyncMock()

    await run_on_finish(runner, run, run_repo)

    assert comment_called, "comment step must run when _pr_closed_cancel is not set"


# ─── _cancel_if_pr_closed: recovery path teardown ────────────────────────────


async def test_cancel_if_pr_closed_calls_teardown_for_waiting_agent():
    """_cancel_if_pr_closed invokes _pr_closed_teardown when PR is merged (waiting_agent path)."""
    from app.domain.models.graph_run import GraphRun
    from app.core.container import ApplicationContainer

    _github = FakeGitHub(_pull(state="closed", merged=True))
    _run_repo = AsyncMock()
    _run_repo.update = AsyncMock()

    class _Container:
        github = _github
        run_repository = _run_repo
        _pr_closed_reason = ApplicationContainer._pr_closed_reason
        _pr_guard_opted_out = ApplicationContainer._pr_guard_opted_out
        _trigger_pr = staticmethod(ApplicationContainer._trigger_pr)

    run = GraphRun(id="r-wa", graph_id="wf", status="waiting_agent")
    run.state = {"trigger_payload": {"repo": "acme/api", "pr_number": "7", "installation_id": "42"}}

    runner_mock = MagicMock()

    teardown_calls: list = []

    async def _fake_teardown(runner, run_, repo, **kwargs):
        teardown_calls.append(run_.id)

    with patch(
        "app.core.container.ApplicationContainer._cancel_if_pr_closed",
        wraps=ApplicationContainer._cancel_if_pr_closed,
    ):
        with patch(
            "app.infrastructure.orchestration.yaml_graph._pr_closed_teardown",
            side_effect=_fake_teardown,
        ):
            result = await ApplicationContainer._cancel_if_pr_closed(
                _Container(), run, runner_mock  # type: ignore[arg-type]
            )

    assert result is True
    assert run.status == "cancelled"
    assert teardown_calls == ["r-wa"]


# ─── real-container helpers ──────────────────────────────────────────────────


class RecordingGitHub:
    """GitHub fake whose client records label removals (not a stub)."""

    def __init__(self, pr: dict[str, Any]) -> None:
        self.pr = pr
        self.removed: list[tuple[str, int, str]] = []

    async def client_for(self, installation_id, repos):
        outer = self

        class _Client:
            async def get_pull(self, repo, number):
                return dict(outer.pr)

            async def remove_label(self, repo, number, label):
                outer.removed.append((repo, number, label))
                return True

        return _Client()


_OPT_OUT_DEFINITION = {
    "id": "wf",
    "steps": [{"id": "trigger", "type": "github_trigger", "skip_if_pr_closed": False}],
}

_DEFINITION = {
    "id": "wf",
    "steps": [{"id": "trigger", "type": "github_trigger"}],
    "on_finish": [
        {"id": "release", "type": "github", "operation": "remove_labels", "labels": ["my-claim"]},
        {"id": "explain", "type": "github", "operation": "comment", "text": "x"},
    ],
}


def _run(status: str = "waiting_quota", *, definition: dict | None = None):
    from app.domain.models.graph_run import GraphRun

    run = GraphRun(id="r1", graph_id="wf", status=status)
    run.state = {"trigger_payload": {"repo": "acme/api", "pr_number": "7", "installation_id": "42"}}
    run.workflow_definition = definition
    return run


def _container(github, run_repo=None):
    import asyncio

    from app.core.container import ApplicationContainer

    c = object.__new__(ApplicationContainer)
    c.github = github
    c.run_repository = run_repo or AsyncMock()
    if run_repo is None:
        c.run_repository.list_open_job_runs = AsyncMock(return_value=[])
    c.live_runners = {}
    c.settings = MagicMock(base_url=None, agent_namespace="ns", mcp_broker_enabled=False)
    c.pvc_lease_repository = None
    c.warm_pod_repository = None
    c.tasks = []
    c._spawn_background = lambda coro: c.tasks.append(asyncio.ensure_future(coro))  # type: ignore[method-assign]
    return c


async def _drain(c) -> None:
    import asyncio

    await asyncio.gather(*c.tasks)


# ─── quota resume ────────────────────────────────────────────────────────────


async def test_quota_resume_cancels_merged_pr_with_runner_via_background_teardown():
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    run = _run()
    c.run_repository.claim_quota_resume = AsyncMock(return_value=run)
    runner = MagicMock()
    c.runner_for_run = lambda r: runner  # type: ignore[method-assign]
    c.live_runners[run.id] = runner

    with patch(
        "app.infrastructure.orchestration.yaml_graph._pr_closed_teardown", new_callable=AsyncMock
    ) as teardown:
        assert await c._resume_quota_run("r1") is True
        # Status persisted synchronously, teardown not yet awaited inline.
        assert run.status == "cancelled"
        assert run.state["_pr_closed_cancel"] is True
        c.run_repository.update.assert_called()
        await _drain(c)
    teardown.assert_awaited_once()
    assert run.id not in c.live_runners


async def test_quota_resume_runner_none_releases_label_on_github():
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    run = _run(definition=_DEFINITION)
    c.run_repository.claim_quota_resume = AsyncMock(return_value=run)
    c.runner_for_run = lambda r: None  # type: ignore[method-assign]

    with patch("app.services.agent_cleanup.cleanup_run_agents", new_callable=AsyncMock) as cleanup:
        assert await c._resume_quota_run("r1") is True
        await _drain(c)

    assert run.status == "cancelled"
    # derived from the definition's on_finish, not hard-coded
    assert github.removed == [("acme/api", 7, "my-claim")]
    cleanup.assert_awaited()


async def test_quota_resume_persist_failure_reverts_to_waiting_quota():
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    run = _run()
    c.run_repository.claim_quota_resume = AsyncMock(return_value=run)
    calls: list[str] = []

    async def _update(r):
        calls.append(r.status)
        if len(calls) == 1:
            raise RuntimeError("mongo down")

    c.run_repository.update = _update
    with pytest.raises(RuntimeError):
        await c._resume_quota_run("r1")
    assert calls == ["cancelled", "waiting_quota"]
    assert run.status == "waiting_quota"
    assert "_pr_closed_cancel" not in run.state
    assert github.removed == []


async def _resume_with(
    state_patch: dict, trigger_patch: dict | None = None, definition: dict | None = None
):
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    run = _run(definition=definition)
    run.state = {**run.state, **state_patch}
    run.state["trigger_payload"] = {**run.state["trigger_payload"], **(trigger_patch or {})}
    c.run_repository.claim_quota_resume = AsyncMock(return_value=run)
    runner = MagicMock()
    runner.run_in_background = MagicMock()
    c.runner_for_run = lambda r: runner  # type: ignore[method-assign]
    c._spawn_background = lambda coro: coro.close()  # type: ignore[method-assign]
    with patch(
        "app.infrastructure.orchestration.yaml_graph._pr_closed_teardown", new_callable=AsyncMock
    ):
        try:
            await c._resume_quota_run("r1")
        except Exception:  # resume of a MagicMock runner may blow up; only status matters
            pass
    return run


async def test_quota_resume_closed_event_run_not_cancelled():
    run = await _resume_with({}, {"action": "closed"})
    assert run.status != "cancelled"
    assert "_pr_closed_cancel" not in run.state


async def test_quota_resume_opted_out_run_not_cancelled():
    run = await _resume_with({}, definition=_OPT_OUT_DEFINITION)
    assert run.status != "cancelled"
    assert "_pr_closed_cancel" not in run.state


async def test_quota_resume_default_run_still_cancelled():
    run = await _resume_with({}, {"action": "opened"})
    assert run.status == "cancelled"


async def test_cancel_if_pr_closed_honours_opt_out():
    c = _container(RecordingGitHub(_pull(state="closed", merged=True)))
    run = _run("waiting_agent")
    run.workflow_definition = _OPT_OUT_DEFINITION
    assert await c._cancel_if_pr_closed(run, None) is False
    assert run.status == "waiting_agent"


async def _park_then_resume(definition: dict, opted_out: bool):
    """trigger node -> quota park through stream_graph_to_pause -> quota resume."""
    from app.infrastructure.orchestration import yaml_graph
    from app.infrastructure.orchestration.usage_limits import QuotaParked

    github = RecordingGitHub(_pull(state="open", merged=False))  # open at trigger time
    trigger = _build_trigger_node(github, skip_if_pr_closed=not opted_out)
    run = _run("running", definition=definition)
    payload = run.state["trigger_payload"]

    class _Graph:
        async def astream(self, *a, **k):
            out = await trigger({"trigger_payload": payload})
            yield {"trigger": out}
            raise QuotaParked("k", "agent", "quota")

        async def aget_state(self, config):
            return MagicMock(values={}, next=(), tasks=[])

    runner = MagicMock()
    runner.graph = _Graph()
    runner.steps = definition["steps"]
    run_repo = AsyncMock()
    await yaml_graph.stream_graph_to_pause(runner, run, run_repo, {"trigger_payload": payload}, None)
    assert run.status == "waiting_quota"

    github.pr = _pull(state="closed", merged=True)  # merged while parked
    c = _container(github)
    c.run_repository.claim_quota_resume = AsyncMock(return_value=run)
    resume_runner = MagicMock()
    resume_runner.run_in_background = MagicMock()
    c.runner_for_run = lambda r: resume_runner  # type: ignore[method-assign]
    c._spawn_background = lambda coro: coro.close()  # type: ignore[method-assign]
    with patch(
        "app.infrastructure.orchestration.yaml_graph._pr_closed_teardown", new_callable=AsyncMock
    ):
        try:
            await c._resume_quota_run("r1")
        except Exception:
            pass
    return run


async def test_opted_out_run_survives_pause_and_quota_resume():
    run = await _park_then_resume(_OPT_OUT_DEFINITION, opted_out=True)
    assert run.status != "cancelled"
    assert "_pr_closed_cancel" not in run.state


async def test_default_run_still_cancelled_after_pause_and_quota_resume():
    run = await _park_then_resume(_DEFINITION, opted_out=False)
    assert run.status == "cancelled"


# ─── runner-less teardown / recovery ─────────────────────────────────────────


async def test_cancel_if_pr_closed_runner_none_releases_label():
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    run = _run("waiting_agent")
    with patch("app.services.agent_cleanup.cleanup_run_agents", new_callable=AsyncMock) as cleanup:
        assert await c._cancel_if_pr_closed(run, None) is True
    assert run.status == "cancelled"
    assert github.removed == [("acme/api", 7, "carrier-fixing")]  # fallback label
    cleanup.assert_awaited()
    c.run_repository.list_open_job_runs.assert_awaited()


async def test_recover_run_no_runner_closed_pr_cancels_and_releases():
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    c._build_runner_for_recovery = lambda r: None  # type: ignore[method-assign]
    run = _run("waiting_agent", definition=_DEFINITION)
    with patch("app.services.agent_cleanup.cleanup_run_agents", new_callable=AsyncMock):
        await c._recover_run(run)
    assert run.status == "cancelled"
    assert run.state["_pr_closed_cancel"] is True
    assert github.removed == [("acme/api", 7, "my-claim")]


async def test_recover_run_no_runner_open_pr_fails_but_releases():
    github = RecordingGitHub(_pull())
    c = _container(github)
    c._build_runner_for_recovery = lambda r: None  # type: ignore[method-assign]
    run = _run("waiting_agent")
    with patch("app.services.agent_cleanup.cleanup_run_agents", new_callable=AsyncMock):
        await c._recover_run(run)
    assert run.status == "failed"
    assert "Workflow definition not available" in run.state["error"]
    assert github.removed == [("acme/api", 7, "carrier-fixing")]


async def test_recover_run_waiting_approval_guard_cancels():
    github = RecordingGitHub(_pull(state="closed", merged=True))
    c = _container(github)
    runner = MagicMock()
    runner.steps = []
    c._build_runner_for_recovery = lambda r: runner  # type: ignore[method-assign]
    run = _run("waiting_approval")
    with patch(
        "app.infrastructure.orchestration.yaml_graph._pr_closed_teardown", new_callable=AsyncMock
    ) as teardown:
        await c._recover_run(run)
    assert run.status == "cancelled"
    teardown.assert_awaited_once()


def test_claim_labels_prefers_definition_and_skips_templates():
    from app.core.container import ApplicationContainer

    d = {"on_finish": [{"type": "github", "operation": "remove_labels", "labels": "a, {x}, b"}]}
    assert ApplicationContainer._claim_labels(_run(definition=d)) == ["a", "b"]
    assert ApplicationContainer._claim_labels(_run()) == ["carrier-fixing"]


# ─── _stream_graph_to_pause: PrClosedError branch ────────────────────────────


async def test_stream_graph_to_pause_pr_closed_error_cancels_and_tears_down():
    from app.domain.models.graph_run import GraphRun
    from app.infrastructure.orchestration import yaml_graph

    run = GraphRun(id="r9", graph_id="wf", status="running")
    run.state = {}
    run_repo = AsyncMock()

    class _Graph:
        async def astream(self, *a, **k):
            raise PrClosedError("PR #7 in acme/api is merged — nothing to do")
            yield  # pragma: no cover

    runner = MagicMock()
    runner.graph = _Graph()
    runner._pvc_lease_repository = None
    with patch.object(yaml_graph, "_pr_closed_teardown", new_callable=AsyncMock) as teardown:
        await yaml_graph.stream_graph_to_pause(runner, run, run_repo, None, None)
    assert run.status == "cancelled"
    assert run.state["_pr_closed_cancel"] is True
    assert "merged" in run.state["error"]
    teardown.assert_awaited_once()


# ─── check_pr_open fails open; child fence order ─────────────────────────────


async def test_check_pr_open_api_error_fails_open():
    github = FakeGitHub(_pull())

    async def _client_for(installation_id, repos):
        client = MagicMock()
        client.get_pull = AsyncMock(side_effect=RuntimeError("502"))
        return client

    github.client_for = _client_for  # type: ignore[method-assign]
    node = _build_github_node(github)
    out = await node({"trigger_payload": {"repo": "acme/api", "pr_number": 7}})
    assert out["check"]["ok"] is True
    assert out["check"]["result"]["checked"] is False


async def test_cancel_child_runs_fences_before_agent_cleanup():
    from app.infrastructure.orchestration.yaml_graph import _cancel_child_runs

    order: list[str] = []
    child = MagicMock()
    child.id = "c1"
    repo = AsyncMock()
    repo.list_open_job_runs = AsyncMock(return_value=[child])

    async def _close(cid, reason):
        order.append("close")

    async def _cleanup(cid, settings, **kw):
        order.append("cleanup")

    repo.close_job_run = _close
    run = MagicMock()
    run.id = "p"
    with patch("app.services.agent_cleanup.cleanup_run_agents", _cleanup):
        await _cancel_child_runs(run, repo)
    assert order == ["close", "cleanup"]
