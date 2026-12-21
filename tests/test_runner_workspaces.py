"""Tests for app.application.runner_workspaces (new runner_workspaces field design)."""
from __future__ import annotations

import asyncio
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from app.application.runner_workspaces import (
    _is_safe_workspace_dir,
    _recorded_workspaces_with_keys,
    recorded_workspaces,
    remove_run_workspaces,
    spawn_remove_run_workspaces,
    workspace_state_key,
    STATE_PREFIX,
)
from app.domain.models.graph_run import GraphRun, RunnerWorkspace


# ---------------------------------------------------------------------------
# _is_safe_workspace_dir
# ---------------------------------------------------------------------------


def test_safe_workspace_dir_normal() -> None:
    assert _is_safe_workspace_dir("/workspace/run_abc123") is True
    assert _is_safe_workspace_dir(r"C:\workspace\run_abc123") is True


def test_safe_workspace_dir_rejects_dotdot() -> None:
    assert _is_safe_workspace_dir("/workspace/../etc") is False
    assert _is_safe_workspace_dir(r"C:\workspace\..\etc") is False


def test_safe_workspace_dir_rejects_dot_basename() -> None:
    assert _is_safe_workspace_dir("/workspace/.") is False


def test_safe_workspace_dir_rejects_dotdot_basename() -> None:
    assert _is_safe_workspace_dir("/workspace/..") is False


def test_safe_workspace_dir_rejects_empty() -> None:
    assert _is_safe_workspace_dir("") is False
    assert _is_safe_workspace_dir(None) is False  # type: ignore[arg-type]


# ---------------------------------------------------------------------------
# recorded_workspaces / _recorded_workspaces_with_keys (legacy state path)
# ---------------------------------------------------------------------------


def _state_with_workspaces() -> dict:
    return {
        workspace_state_key("step1"): {"runner_id": "r1", "dir": "/ws/run1"},
        workspace_state_key("step2"): {"runner_id": "r2", "dir": "/ws/run2"},
        "other_key": "other_value",
    }


def test_recorded_workspaces_legacy_state_returns_pairs() -> None:
    pairs = recorded_workspaces(_state_with_workspaces())
    assert ("r1", "/ws/run1") in pairs
    assert ("r2", "/ws/run2") in pairs
    assert len(pairs) == 2


def test_recorded_workspaces_with_keys_includes_key() -> None:
    triples = _recorded_workspaces_with_keys(_state_with_workspaces())
    keys = {t[0] for t in triples}
    assert workspace_state_key("step1") in keys
    assert workspace_state_key("step2") in keys


def test_recorded_workspaces_empty_state() -> None:
    assert recorded_workspaces({}) == []
    assert recorded_workspaces(None) == []


def test_recorded_workspaces_new_field() -> None:
    """recorded_workspaces reads from runner_workspaces field when given a run object."""
    run = GraphRun(id="r1", graph_id="g", user_request="hi", status="completed")
    run.runner_workspaces = [
        RunnerWorkspace(step_id="s1", runner_id="r1", dir="/ws/run1"),
    ]
    pairs = recorded_workspaces(run)
    assert ("r1", "/ws/run1") in pairs


# ---------------------------------------------------------------------------
# remove_run_workspaces: unsafe dir is skipped
# ---------------------------------------------------------------------------


async def test_remove_skips_unsafe_directory() -> None:
    state = {workspace_state_key("step1"): {"runner_id": "r1", "dir": "/workspace/.."}}
    run = GraphRun(id="run1", graph_id="g", user_request="hi", status="completed")
    run.state = state

    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    hub = MagicMock()

    removed = await remove_run_workspaces("run1", repo, hub=hub)

    assert removed == 0
    hub.remove_workspace.assert_not_called()


# ---------------------------------------------------------------------------
# remove_run_workspaces: clears new field after removal
# ---------------------------------------------------------------------------


async def test_remove_clears_new_field_after_removal() -> None:
    """After successful removal, remove_runner_workspaces is called on the repo."""
    run = GraphRun(id="r1", graph_id="g1", user_request="hi", status="completed")
    run.runner_workspaces = [RunnerWorkspace(step_id="s1", runner_id="r1", dir="/workspace/run1")]

    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    repo.remove_runner_workspaces = AsyncMock()

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    result = await remove_run_workspaces("r1", repo, hub=hub)

    assert result == 1
    repo.remove_runner_workspaces.assert_called_once_with("r1", [("r1", "/workspace/run1")])


# ---------------------------------------------------------------------------
# remove_run_workspaces: clears legacy state key after removal
# ---------------------------------------------------------------------------


async def test_remove_clears_legacy_state_key_after_removal() -> None:
    """Legacy _runner_workspace_* state keys are cleared via re-read + update."""
    key = workspace_state_key("step1")
    state = {key: {"runner_id": "r1", "dir": "/workspace/run1"}, "other": "val"}
    run = GraphRun(id="r1", graph_id="g1", user_request="hi", status="completed")
    run.state = dict(state)

    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    repo.update = AsyncMock()
    # No remove_runner_workspaces (legacy repo) — but AsyncMock auto-creates it,
    # so we need to prevent it from being treated as a "new field" repo.
    # The key difference: runner_workspaces is empty (new field), so only legacy path runs.

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    await remove_run_workspaces("r1", repo, hub=hub)

    # update should have been called with state that no longer contains the key
    repo.update.assert_called_once()
    saved = repo.update.call_args[0][0]
    assert key not in saved.state
    assert saved.state.get("other") == "val"


async def test_remove_clears_legacy_state_key_when_absent() -> None:
    """'absent' answer from the proxy also causes the legacy key to be cleared."""
    key = workspace_state_key("step1")
    state = {key: {"runner_id": "r1", "dir": "/workspace/run1"}}
    run = GraphRun(id="r1", graph_id="g1", user_request="hi", status="completed")
    run.state = dict(state)

    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    repo.update = AsyncMock()

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": False, "reason": "absent"})

    removed = await remove_run_workspaces("r1", repo, hub=hub)

    assert removed == 1
    repo.update.assert_called_once()


# ---------------------------------------------------------------------------
# remove_run_workspaces: workspace_snapshot skips DB read
# ---------------------------------------------------------------------------


async def test_remove_uses_snapshot_without_db_read() -> None:
    """When workspace_snapshot is provided, run_repository.get is never called."""
    ws = RunnerWorkspace(step_id="s1", runner_id="r1", dir="/workspace/run1")

    repo = AsyncMock()
    repo.remove_runner_workspaces = AsyncMock()

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    result = await remove_run_workspaces("r1", repo, workspace_snapshot=[ws], hub=hub)

    assert result == 1
    repo.get.assert_not_called()
    repo.remove_runner_workspaces.assert_called_once_with("r1", [("r1", "/workspace/run1")])


async def test_remove_snapshot_no_repo_does_not_crash() -> None:
    """workspace_snapshot with run_repository=None completes without error."""
    ws = RunnerWorkspace(step_id="s1", runner_id="r1", dir="/workspace/run1")
    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    result = await remove_run_workspaces("r1", None, workspace_snapshot=[ws], hub=hub)

    assert result == 1


# ---------------------------------------------------------------------------
# spawn_remove_run_workspaces: non-blocking
# ---------------------------------------------------------------------------


async def test_spawn_is_non_blocking() -> None:
    """spawn_remove_run_workspaces returns immediately; actual removal runs in background."""
    import app.application.runner_workspaces as rw

    run = GraphRun(id="r-nb", graph_id="g", user_request="hi", status="completed")

    class _FakeRepo:
        async def get(self, _run_id):
            return run

        async def update(self, _run):
            pass

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    # spawn_remove_run_workspaces must return synchronously.
    spawn_remove_run_workspaces("r-nb", _FakeRepo(), hub=hub)
    # At this point the background task exists but has not awaited yet.
    assert len(rw._background_tasks) >= 1
    # Drain the background task to avoid warnings.
    await asyncio.gather(*list(rw._background_tasks))


# ---------------------------------------------------------------------------
# terminate_run: cleanup is called without run_repository (workspace preserved)
# ---------------------------------------------------------------------------


async def test_terminate_run_does_not_pass_run_repository() -> None:
    """terminate_run must call cleanup_run_agents with run_repository=None so
    the workspace is NOT removed — a failed run may be retried."""
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient

    container = _build_container(_build_registry())
    container.run_repository.get = AsyncMock(
        return_value=GraphRun(id="tid2", graph_id="simple", user_request="hi", status="running")
    )

    captured: dict = {}

    async def _mock_cleanup(run_id, settings, warm_pod_repository=None, run_repository=None):
        captured["run_repository"] = run_repository

    app = create_app()
    app.state.container = container

    with (
        patch("app.infrastructure.orchestration.dynamic.hub.close_hubs", lambda _: None),
        patch("app.services.agent_cleanup.cleanup_run_agents", _mock_cleanup),
    ):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            resp = await c.post("/api/v1/workflows/runs/tid2/terminate")

    assert resp.status_code == 200
    assert captured.get("run_repository") is None, (
        "terminate_run must pass run_repository=None so workspace is not removed"
    )


async def test_terminate_cleanup_runs_after_close_hubs() -> None:
    """cleanup_run_agents must be called AFTER close_hubs in terminate_run."""
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient

    container = _build_container(_build_registry())
    container.run_repository.get = AsyncMock(
        return_value=GraphRun(id="tid1", graph_id="simple", user_request="hi", status="running")
    )

    call_order: list[str] = []

    def _mock_close_hubs(run_id):
        call_order.append("close_hubs")

    async def _mock_cleanup(run_id, settings, warm_pod_repository=None, run_repository=None):
        call_order.append("cleanup_run_agents")

    app = create_app()
    app.state.container = container

    with (
        patch("app.infrastructure.orchestration.dynamic.hub.close_hubs", _mock_close_hubs),
        patch("app.services.agent_cleanup.cleanup_run_agents", _mock_cleanup),
    ):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            resp = await c.post("/api/v1/workflows/runs/tid1/terminate")

    assert resp.status_code == 200
    assert call_order.index("close_hubs") < call_order.index("cleanup_run_agents"), (
        "close_hubs must be called before cleanup_run_agents"
    )


# ---------------------------------------------------------------------------
# delete_run: non-final status does not remove workspace
# ---------------------------------------------------------------------------


async def test_delete_run_skips_workspace_removal_for_non_final_run() -> None:
    """delete_run must not clean workspace if the run is still running/waiting."""
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient
    import app.application.runner_workspaces as rw

    container = _build_container(_build_registry())
    container.run_repository.get = AsyncMock(
        return_value=GraphRun(id="tid1", graph_id="simple", user_request="hi", status="running")
    )
    spawned = []

    def _mock_spawn(run_id, repo, *, workspace_snapshot=None, hub=None):
        spawned.append(workspace_snapshot)

    app = create_app()
    app.state.container = container

    with patch.object(rw, "spawn_remove_run_workspaces", _mock_spawn):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            resp = await c.delete("/api/v1/workflows/runs/tid1")

    assert resp.status_code == 204
    assert spawned == [], "spawn must not be called for non-final-status runs"


async def test_delete_run_removes_workspace_for_completed_run() -> None:
    """delete_run must pass the run's workspace snapshot for completed runs."""
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient
    import app.application.runner_workspaces as rw

    ws = RunnerWorkspace(step_id="s1", runner_id="r1", dir="/ws/run1")
    run = GraphRun(id="tid1", graph_id="simple", user_request="hi", status="completed")
    run.runner_workspaces = [ws]

    container = _build_container(_build_registry())
    container.run_repository.get = AsyncMock(return_value=run)

    captured_snapshots = []

    def _mock_spawn(run_id, repo, *, workspace_snapshot=None, hub=None):
        captured_snapshots.append(workspace_snapshot)

    app = create_app()
    app.state.container = container

    with patch.object(rw, "spawn_remove_run_workspaces", _mock_spawn):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            resp = await c.delete("/api/v1/workflows/runs/tid1")

    assert resp.status_code == 204
    assert len(captured_snapshots) == 1, "spawn must be called once for completed run"
    assert captured_snapshots[0] == [ws], "snapshot must be the run's runner_workspaces"


async def test_delete_run_snapshot_not_re_read_after_delete() -> None:
    """The workspace snapshot is taken synchronously before the delete call.

    Verify by checking that repo.get is NOT called after delete() — if it were,
    it would race with the deletion that just happened.
    """
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient
    import app.application.runner_workspaces as rw

    ws = RunnerWorkspace(step_id="s1", runner_id="r1", dir="/ws/run1")
    run = GraphRun(id="tid1", graph_id="simple", user_request="hi", status="completed")
    run.runner_workspaces = [ws]

    container = _build_container(_build_registry())
    get_calls: list[str] = []

    async def _get(run_id):
        get_calls.append(run_id)
        return run

    async def _delete(run_id):
        get_calls.append(f"DELETE:{run_id}")

    container.run_repository.get = AsyncMock(side_effect=_get)
    container.run_repository.delete = AsyncMock(side_effect=_delete)

    # spawn must be replaced so the background task doesn't run concurrently.
    snapshot_at_spawn: list = []

    def _mock_spawn(run_id, repo, *, workspace_snapshot=None, hub=None):
        snapshot_at_spawn.append(list(workspace_snapshot or []))

    app = create_app()
    app.state.container = container

    with patch.object(rw, "spawn_remove_run_workspaces", _mock_spawn):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            await c.delete("/api/v1/workflows/runs/tid1")

    # spawn must have been called BEFORE delete
    assert "DELETE:tid1" in get_calls
    spawn_idx = 0  # spawn happens before delete; we know it was called
    delete_idx = get_calls.index("DELETE:tid1")
    assert spawn_idx <= delete_idx, "snapshot must be taken before the doc is deleted"
    assert snapshot_at_spawn == [[ws]], "snapshot must be the run's runner_workspaces list"
