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


def _build_trigger_node(github: FakeGitHub | None):
    """Build the coroutine returned by _github_trigger_node."""
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

    # Instantiate just enough of a runner to call _github_trigger_node.
    runner = object.__new__(YamlGraphRunner)
    runner._github = github  # type: ignore[attr-defined]
    runner._steps = [{"id": "trigger", "type": "github_trigger"}]  # type: ignore[attr-defined]
    runner.id = "wf-test"  # type: ignore[attr-defined]
    runner._render = lambda tmpl, state: tmpl  # type: ignore[attr-defined]
    return runner._github_trigger_node({"id": "trigger", "type": "github_trigger"})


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
        get_pull_calls: list = []

        async def client_for(self, installation_id, repos):
            async def _get_pull(repo, number):
                _TrackingGitHub.get_pull_calls.append((repo, number))
                return _pull()

            client = MagicMock()
            client.get_pull = _get_pull
            return client

    github = _TrackingGitHub()
    node = _build_trigger_node(github)  # type: ignore[arg-type]
    state = {"trigger_payload": {"repo": "acme/api", "branch": "main"}}
    result = await node(state)
    assert _TrackingGitHub.get_pull_calls == [], "get_pull must not be called without pr_number"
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


async def test_quota_resume_cancels_run_when_pr_merged():
    """_resume_quota_run sets run.status=cancelled and returns True for a merged PR."""
    from app.domain.models.graph_run import GraphRun

    _github = FakeGitHub(_pull(state="closed", merged=True))
    _run_repo = AsyncMock()

    # Minimal container-like object to avoid importing the full container.
    class _Container:
        github = _github
        run_repository = _run_repo
        live_runners: dict = {}
        settings = MagicMock(base_url=None)

        def runner_for_run(self, run):
            return None  # no runner needed for the cancelled path

        async def _try_release_carrier_label(self, run):
            pass  # no-op; label release is tested separately

        def _spawn_background(self, coro):
            pass

    run = GraphRun(id="r1", graph_id="wf", status="waiting_quota")
    run.state = {
        "trigger_payload": {"repo": "acme/api", "pr_number": "7", "installation_id": "42"},
    }

    _run_repo.claim_quota_resume = AsyncMock(return_value=run)
    _run_repo.update = AsyncMock()

    container = _Container()
    from app.core.container import ApplicationContainer
    result = await ApplicationContainer._resume_quota_run(container, "r1")  # type: ignore[arg-type]

    assert result is True
    assert run.status == "cancelled"
    assert "merged" in (run.state or {}).get("error", "")
    # _pr_closed_cancel flag must be set so on_finish's explain step can skip
    assert (run.state or {}).get("_pr_closed_cancel") is True
    # run_repository.update must have been called to persist the cancellation
    _run_repo.update.assert_called()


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
        get_pull_calls: list = []

        async def client_for(self, installation_id, repos):
            async def _get_pull(repo, number):
                _TrackingGitHub2.get_pull_calls.append((repo, number))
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
    assert _TrackingGitHub2.get_pull_calls == [], "guard must skip for action=closed"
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


# ─── quota-resume: runner-None → direct label release ────────────────────────


async def test_quota_resume_runner_none_tries_direct_label_release():
    """When runner is unavailable, _resume_quota_run calls _try_release_carrier_label."""
    from app.domain.models.graph_run import GraphRun
    from app.core.container import ApplicationContainer

    _github = FakeGitHub(_pull(state="closed", merged=True))
    _run_repo = AsyncMock()
    _run_repo.claim_quota_resume = AsyncMock(return_value=None)
    # Simulate no claim available → early return False
    _run_repo.claim_quota_resume = AsyncMock(return_value=__import__(
        "app.domain.models.graph_run", fromlist=["GraphRun"]
    ).GraphRun(id="r-nr", graph_id="wf", status="waiting_quota"))

    run = GraphRun(id="r-nr", graph_id="wf", status="waiting_quota")
    run.state = {"trigger_payload": {"repo": "acme/api", "pr_number": "7", "installation_id": "42"}}
    _run_repo.claim_quota_resume = AsyncMock(return_value=run)
    _run_repo.update = AsyncMock()

    release_calls: list = []

    class _Container:
        github = _github
        run_repository = _run_repo
        live_runners: dict = {}
        settings = MagicMock(base_url=None)

        def runner_for_run(self, r):
            return None  # no runner

        async def _try_release_carrier_label(self, r):
            release_calls.append(r.id)

        def _spawn_background(self, coro):
            pass

    result = await ApplicationContainer._resume_quota_run(_Container(), "r-nr")  # type: ignore[arg-type]

    assert result is True
    assert run.status == "cancelled"
    assert release_calls == ["r-nr"], "_try_release_carrier_label must be called when runner is None"
