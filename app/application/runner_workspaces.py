"""Remove a finished run's directories on connected machines (acp-web-proxy runners).

An ACP step on a runner works in ``<machine workspace>/<run_id>`` (see
``app.steps.acp_executor._session_cwd``); acp-web-proxy creates that directory
and, until the run asks, keeps it.  The executor records each such directory
as a ``RunnerWorkspace`` entry in ``GraphRun.runner_workspaces`` via
``MongoGraphRunRepository.add_runner_workspace``; when the run ends
(``app.services.agent_cleanup``) every recorded directory is removed with
``_proxy/remove_workspace`` on the machine's control socket.

Backward compat: runs recorded before the ``runner_workspaces`` field existed
still have their entries in ``run.state`` under ``_runner_workspace_<step_id>``
keys.  The removal path reads both sources and drops the legacy state keys on
success.

Best-effort and never raises: a machine that is offline, runs an older
acp-web-proxy, or did not enable clean-up (``workspace_autoclean_days: -1``)
keeps the directory; the proxy's own periodic clean-up is the fallback.  A
directory set with ``agent_input.acp_cwd`` is the user's own and never recorded.

Callers should use ``spawn_remove_run_workspaces`` (fire-and-forget) rather than
awaiting ``remove_run_workspaces`` directly, so workspace I/O does not block
the finalization path.
"""
from __future__ import annotations

import asyncio
import logging
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from app.domain.models.graph_run import RunnerWorkspace

logger = logging.getLogger(__name__)

# Legacy: runs created before the runner_workspaces field stored entries here.
STATE_PREFIX = "_runner_workspace_"

# Keep references to background tasks so they are not GC-collected before they finish.
_background_tasks: set[asyncio.Task] = set()


def workspace_state_key(step_id: str) -> str:
    """Legacy run.state key for step *step_id* (kept for backward-compat read path)."""
    return f"{STATE_PREFIX}{step_id}"


def _is_safe_workspace_dir(directory: str) -> bool:
    """Return True if *directory* is safe to pass to remove_workspace (defense in depth).

    Rejects directories whose last path component is ``.`` or ``..``, and any
    path that contains a ``..`` component (path traversal).
    """
    if not directory or not isinstance(directory, str):
        return False
    parts = [p for p in directory.replace("\\", "/").split("/") if p]
    if not parts:
        return False
    if ".." in parts or parts[-1] == ".":
        return False
    return True


def _workspaces_from_new_field(run: Any) -> list[tuple[str, str]]:
    """Read ``(runner_id, dir)`` pairs from ``run.runner_workspaces`` (new field)."""
    items = getattr(run, "runner_workspaces", None) or []
    seen: set[tuple[str, str]] = set()
    out: list[tuple[str, str]] = []
    for w in items:
        runner_id = getattr(w, "runner_id", None) or (w.get("runner_id") if isinstance(w, dict) else None)
        directory = getattr(w, "dir", None) or (w.get("dir") if isinstance(w, dict) else None)
        if isinstance(runner_id, str) and runner_id and isinstance(directory, str) and directory:
            pair = (runner_id, directory)
            if pair not in seen:
                seen.add(pair)
                out.append(pair)
    return out


def _workspaces_from_legacy_state(state: Any) -> list[tuple[str, str, str]]:
    """Read ``(state_key, runner_id, dir)`` triples from legacy ``_runner_workspace_*`` state keys."""
    found: list[tuple[str, str, str]] = []
    seen: set[tuple[str, str]] = set()
    if not isinstance(state, dict):
        return []
    for key, value in state.items():
        if not isinstance(key, str) or not key.startswith(STATE_PREFIX) or not isinstance(value, dict):
            continue
        runner_id, directory = value.get("runner_id"), value.get("dir")
        if isinstance(runner_id, str) and runner_id and isinstance(directory, str) and directory:
            pair = (runner_id, directory)
            if pair not in seen:
                seen.add(pair)
                found.append((key, runner_id, directory))
    return sorted(found)


def recorded_workspaces(run_or_state: Any) -> list[tuple[str, str]]:
    """All ``(runner_id, dir)`` pairs for a run; supports new field and legacy state."""
    if isinstance(run_or_state, dict):
        # Legacy: called with run.state directly
        return [(rid, d) for _, rid, d in _workspaces_from_legacy_state(run_or_state)]
    # New: called with the run object
    pairs: list[tuple[str, str]] = list(_workspaces_from_new_field(run_or_state))
    state = getattr(run_or_state, "state", None)
    seen = set(pairs)
    for _, rid, d in _workspaces_from_legacy_state(state):
        if (rid, d) not in seen:
            pairs.append((rid, d))
            seen.add((rid, d))
    return pairs


def _recorded_workspaces_with_keys(state: Any) -> list[tuple[str, str, str]]:
    """Legacy helper: ``(state_key, runner_id, dir)`` triples from ``_runner_workspace_*`` state."""
    return _workspaces_from_legacy_state(state)


def _build_workspace_snapshot(run: Any) -> list["RunnerWorkspace"]:
    """Build a full workspace snapshot from both the new field and legacy state keys.

    Use this in ``delete_run`` to capture both sources before the document is
    deleted, so the background removal task does not need to re-read a
    no-longer-existing document.
    """
    from app.domain.models.graph_run import RunnerWorkspace  # local import to avoid circular
    seen: set[tuple[str, str]] = set()
    result: list[RunnerWorkspace] = []
    # --- new field ---
    for w in (getattr(run, "runner_workspaces", None) or []):
        pair = (w.runner_id, w.dir)
        if pair not in seen:
            seen.add(pair)
            result.append(w)
    # --- legacy state keys ---
    state = getattr(run, "state", None)
    for state_key, runner_id, directory in _workspaces_from_legacy_state(state):
        pair = (runner_id, directory)
        if pair not in seen:
            seen.add(pair)
            step_id = state_key[len(STATE_PREFIX):]
            result.append(RunnerWorkspace(step_id=step_id, runner_id=runner_id, dir=directory))
    return result


async def remove_run_workspaces(
    run_id: str,
    run_repository: Any,
    *,
    workspace_snapshot: list["RunnerWorkspace"] | None = None,
    hub: Any = None,
) -> int:
    """Ask the machines that ran *run_id*'s steps to delete its directories.

    *workspace_snapshot* — if provided, use this list of ``RunnerWorkspace``
    objects instead of loading the run from *run_repository*.  Pass a snapshot
    when the run document is about to be deleted (delete_run) so the background
    task does not re-read a document that may no longer exist.

    Returns the number of directories successfully removed.
    """
    if run_repository is None and workspace_snapshot is None:
        return 0

    if workspace_snapshot is not None:
        # Caller provided a snapshot: use it directly (do not read from DB).
        new_field_pairs = [(w.runner_id, w.dir) for w in workspace_snapshot]
        legacy_triples: list[tuple[str, str, str]] = []
        run_for_legacy: Any = None
    else:
        try:
            run_for_legacy = await run_repository.get(run_id)
        except Exception:  # noqa: BLE001
            logger.debug("run %s: could not load run to remove workspaces", run_id, exc_info=True)
            return 0
        new_field_pairs = _workspaces_from_new_field(run_for_legacy)
        legacy_triples = _workspaces_from_legacy_state(getattr(run_for_legacy, "state", None))

    if hub is None:
        from app.application.runners import get_runner_hub
        hub = get_runner_hub()

    removed = 0
    # Track what was removed for post-cleanup.
    removed_new_pairs: list[tuple[str, str]] = []
    removed_legacy_keys: list[str] = []

    # --- new field ---
    for runner_id, directory in new_field_pairs:
        if not _is_safe_workspace_dir(directory):
            logger.warning("run %s: skipping workspace removal for unsafe dir %r on machine %s",
                           run_id, directory, runner_id)
            continue
        try:
            result = await hub.remove_workspace(runner_id, directory)
        except Exception as exc:  # noqa: BLE001
            logger.info("run %s: workspace %s on machine %s kept: %s", run_id, directory, runner_id, exc)
            continue
        reason = result.get("reason")
        if result.get("removed") or reason == "absent":
            removed += 1
            removed_new_pairs.append((runner_id, directory))
            if reason == "absent":
                logger.info("run %s: workspace %s on machine %s already absent", run_id, directory, runner_id)
            else:
                logger.info("run %s: workspace %s on machine %s removed", run_id, directory, runner_id)
        else:
            logger.info("run %s: workspace %s on machine %s kept: %s",
                        run_id, directory, runner_id, reason or "not removed")

    # --- legacy state keys ---
    seen_new = {(rid, d) for rid, d in new_field_pairs}
    for state_key, runner_id, directory in legacy_triples:
        if (runner_id, directory) in seen_new:
            continue  # already handled above
        if not _is_safe_workspace_dir(directory):
            logger.warning("run %s: skipping legacy workspace removal for unsafe dir %r on machine %s",
                           run_id, directory, runner_id)
            continue
        try:
            result = await hub.remove_workspace(runner_id, directory)
        except Exception as exc:  # noqa: BLE001
            logger.info("run %s: workspace %s on machine %s kept: %s", run_id, directory, runner_id, exc)
            continue
        reason = result.get("reason")
        if result.get("removed") or reason == "absent":
            removed += 1
            removed_legacy_keys.append(state_key)
            if reason == "absent":
                logger.info("run %s: legacy workspace %s on machine %s already absent", run_id, directory, runner_id)
            else:
                logger.info("run %s: legacy workspace %s on machine %s removed", run_id, directory, runner_id)
        else:
            logger.info("run %s: legacy workspace %s on machine %s kept: %s",
                        run_id, directory, runner_id, reason or "not removed")

    # --- clear handled records from the DB ---
    if removed_new_pairs and run_repository is not None:
        try:
            remove_ws = getattr(run_repository, "remove_runner_workspaces", None)
            if callable(remove_ws):
                await remove_ws(run_id, removed_new_pairs)
        except Exception:  # noqa: BLE001
            logger.debug("run %s: could not clear new workspace records", run_id, exc_info=True)

    if removed_legacy_keys and run_repository is not None:
        try:
            unset_fn = getattr(run_repository, "unset_state_keys", None)
            if callable(unset_fn):
                # Atomic path: $unset state.<key> directly.
                # Keys containing '.' are skipped by unset_state_keys (logged there).
                await unset_fn(run_id, removed_legacy_keys)
            else:
                # Fallback for repos that pre-date unset_state_keys.
                fresh = await run_repository.get(run_id)
                if fresh is not None and fresh.state:
                    keys_set = set(removed_legacy_keys)
                    fresh.state = {k: v for k, v in fresh.state.items() if k not in keys_set}
                    fresh.touch()
                    await run_repository.update(fresh)
        except Exception:  # noqa: BLE001
            logger.debug("run %s: could not clear legacy workspace state keys", run_id, exc_info=True)

    return removed


def spawn_remove_run_workspaces(
    run_id: str,
    run_repository: Any,
    *,
    workspace_snapshot: list["RunnerWorkspace"] | None = None,
    hub: Any = None,
) -> None:
    """Schedule ``remove_run_workspaces`` as a background asyncio task.

    Pass *workspace_snapshot* when the run document is about to be deleted so
    the background task does not need to re-read a no-longer-existing document.

    The task is kept in ``_background_tasks`` until it completes so it cannot
    be garbage-collected early.
    """
    task = asyncio.create_task(
        remove_run_workspaces(run_id, run_repository, workspace_snapshot=workspace_snapshot, hub=hub)
    )
    _background_tasks.add(task)

    def _on_done(t: asyncio.Task) -> None:
        _background_tasks.discard(t)
        if t.cancelled():
            return
        exc = t.exception()
        if exc is not None:
            logger.error("run %s: background workspace removal failed: %s", run_id, exc, exc_info=exc)

    task.add_done_callback(_on_done)
