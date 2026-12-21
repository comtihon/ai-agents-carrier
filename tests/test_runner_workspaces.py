"""Tests for app.application.runner_workspaces review-finding fixes."""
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
from app.domain.models.graph_run import GraphRun


# ---------------------------------------------------------------------------
# _is_safe_workspace_dir (nit 6)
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
# recorded_workspaces / _recorded_workspaces_with_keys
# ---------------------------------------------------------------------------


def _state_with_workspaces() -> dict:
    return {
        workspace_state_key("step1"): {"runner_id": "r1", "dir": "/ws/run1"},
        workspace_state_key("step2"): {"runner_id": "r2", "dir": "/ws/run2"},
        "other_key": "other_value",
    }


def test_recorded_workspaces_returns_pairs() -> None:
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


# ---------------------------------------------------------------------------
# remove_run_workspaces: unsafe dir is skipped (nit 6)
# ---------------------------------------------------------------------------


async def test_remove_skips_unsafe_directory() -> None:
    state = {workspace_state_key("step1"): {"runner_id": "r1", "dir": "/workspace/.."}}
    run = MagicMock()
    run.state = state
    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    hub = MagicMock()

    removed = await remove_run_workspaces("run1", repo, hub)

    assert removed == 0
    hub.remove_workspace.assert_not_called()


# ---------------------------------------------------------------------------
# remove_run_workspaces: clears state key after removal (nit 7)
# ---------------------------------------------------------------------------


async def test_remove_clears_state_key_after_removal() -> None:
    key = workspace_state_key("step1")
    state = {key: {"runner_id": "r1", "dir": "/workspace/run1"}, "other": "val"}
    run = GraphRun(id="r1", graph_id="g1", user_request="hi", status="completed")
    run.state = dict(state)

    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    repo.update = AsyncMock()

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    await remove_run_workspaces("r1", repo, hub)

    # unset_state_keys is used (atomic partial unset) when the repo supports it.
    # AsyncMock auto-creates the attribute so the unset path is taken.
    repo.unset_state_keys.assert_called_once_with("r1", [key])
    # The fallback full-write path must NOT have been taken.
    repo.update.assert_not_called()


async def test_remove_clears_state_key_when_absent() -> None:
    """'absent' answer from the proxy also causes the key to be cleared."""
    key = workspace_state_key("step1")
    state = {key: {"runner_id": "r1", "dir": "/workspace/run1"}}
    run = GraphRun(id="r1", graph_id="g1", user_request="hi", status="completed")
    run.state = dict(state)

    repo = AsyncMock()
    repo.get = AsyncMock(return_value=run)
    repo.update = AsyncMock()

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": False, "reason": "absent"})

    removed = await remove_run_workspaces("r1", repo, hub)

    assert removed == 1
    repo.unset_state_keys.assert_called_once_with("r1", [key])


# ---------------------------------------------------------------------------
# spawn_remove_run_workspaces: non-blocking (issue 3)
# ---------------------------------------------------------------------------


async def test_spawn_is_non_blocking() -> None:
    """spawn_remove_run_workspaces returns immediately; actual removal runs in background."""
    import app.application.runner_workspaces as rw

    # Build a minimal in-memory repo with a run that has no workspace state.
    run = GraphRun(id="r-nb", graph_id="g", user_request="hi", status="completed")
    run.state = {}

    class _FakeRepo:
        async def get(self, _run_id):
            return run

        async def update(self, _run):
            pass

    hub = MagicMock()
    hub.remove_workspace = AsyncMock(return_value={"removed": True})

    # spawn_remove_run_workspaces must return synchronously.
    spawn_remove_run_workspaces("r-nb", _FakeRepo(), hub)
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


# ---------------------------------------------------------------------------
# delete_run: non-final status does not remove workspace (issue 4)
# ---------------------------------------------------------------------------


async def test_delete_run_skips_workspace_removal_for_non_final_run() -> None:
    """delete_run must not clean workspace if the run is still running/waiting."""
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient

    container = _build_container(_build_registry())
    # running status — workspace should NOT be removed
    container.run_repository.get = AsyncMock(
        return_value=GraphRun(id="tid1", graph_id="simple", user_request="hi", status="running")
    )

    captured: dict = {"run_repository": "SENTINEL"}

    async def _mock_cleanup(run_id, settings, warm_pod_repository=None, run_repository=None):
        captured["run_repository"] = run_repository

    app = create_app()
    app.state.container = container

    with patch("app.services.agent_cleanup.cleanup_run_agents", _mock_cleanup):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            resp = await c.delete("/api/v1/workflows/runs/tid1")

    assert resp.status_code == 204
    assert captured["run_repository"] is None, (
        "run_repository must be None for non-final-status runs so workspace is not removed"
    )


async def test_delete_run_removes_workspace_for_completed_run() -> None:
    """delete_run must pass run_repository for completed runs so workspace IS removed."""
    from app.api.app import create_app
    from tests.test_graphs_api import _build_container, _build_registry
    from httpx import ASGITransport, AsyncClient

    container = _build_container(_build_registry())
    container.run_repository.get = AsyncMock(
        return_value=GraphRun(id="tid1", graph_id="simple", user_request="hi", status="completed")
    )

    captured: dict = {}

    async def _mock_cleanup(run_id, settings, warm_pod_repository=None, run_repository=None):
        captured["run_repository"] = run_repository

    app = create_app()
    app.state.container = container

    with patch("app.services.agent_cleanup.cleanup_run_agents", _mock_cleanup):
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
            resp = await c.delete("/api/v1/workflows/runs/tid1")

    assert resp.status_code == 204
    assert captured["run_repository"] is not None, (
        "run_repository must be passed for completed runs so workspace is removed"
    )


# ---------------------------------------------------------------------------
# terminate_run: cleanup happens after close_hubs (issue 2)
# ---------------------------------------------------------------------------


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
