"""Remove a finished run's directories on connected machines (acp-web-proxy runners).

An ACP step on a runner works in ``<machine workspace>/<run_id>`` (see
``app.steps.acp_executor._session_cwd``); acp-web-proxy creates that
directory and, until the run asks, keeps it. The executor records each such
directory in the run's state under ``_runner_workspace_<step_id>`` =
``{runner_id, dir}``; when the run ends (``app.services.agent_cleanup``) every
recorded directory is removed with ``_proxy/remove_workspace`` on the
machine's control socket.

Best-effort and never raises: a machine that is offline, runs an older
acp-web-proxy, or did not enable clean-up (``workspace_autoclean_days: -1``)
keeps the directory; the proxy's own periodic clean-up is the fallback. A
directory set with ``agent_input.acp_cwd`` is the user's own and never recorded.

Callers should use ``spawn_remove_run_workspaces`` (fire-and-forget) rather
than awaiting ``remove_run_workspaces`` directly, so workspace I/O does not
block the finalization path.
"""
from __future__ import annotations

import asyncio
import logging
from typing import Any

logger = logging.getLogger(__name__)

STATE_PREFIX = "_runner_workspace_"

# Keep references to background tasks so they are not GC-collected before
# they finish.
_background_tasks: set[asyncio.Task] = set()


def workspace_state_key(step_id: str) -> str:
    """The run.state key that records the runner directory of step *step_id*."""
    return f"{STATE_PREFIX}{step_id}"


def _is_safe_workspace_dir(directory: str) -> bool:
    """Return True if *directory* is safe to pass to remove_workspace (defense in depth).

    Rejects directories whose last path component is ``.`` or ``..``, and any path
    that contains a ``..`` component (path traversal).
    """
    if not directory or not isinstance(directory, str):
        return False
    parts = [p for p in directory.replace("\\", "/").split("/") if p]
    if not parts:
        return False
    # Reject ".." anywhere (traversal) or "." as the final name
    if ".." in parts or parts[-1] == ".":
        return False
    return True


def recorded_workspaces(state: Any) -> list[tuple[str, str]]:
    """The distinct ``(runner_id, dir)`` pairs recorded in a run's state."""
    found: set[tuple[str, str]] = set()
    if not isinstance(state, dict):
        return []
    for key, value in state.items():
        if not isinstance(key, str) or not key.startswith(STATE_PREFIX) or not isinstance(value, dict):
            continue
        runner_id, directory = value.get("runner_id"), value.get("dir")
        if isinstance(runner_id, str) and runner_id and isinstance(directory, str) and directory:
            found.add((runner_id, directory))
    return sorted(found)


def _recorded_workspaces_with_keys(state: Any) -> list[tuple[str, str, str]]:
    """Like ``recorded_workspaces`` but returns ``(state_key, runner_id, dir)`` triples."""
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


async def remove_run_workspaces(run_id: str, run_repository: Any, hub: Any = None) -> int:
    """Ask the machines that ran *run_id*'s steps to delete its directories; the number removed."""
    if run_repository is None:
        return 0
    try:
        run = await run_repository.get(run_id)
    except Exception:  # noqa: BLE001 - clean-up must not fail the caller
        logger.debug("run %s: could not load the run to remove its runner workspaces", run_id, exc_info=True)
        return 0
    workspaces = _recorded_workspaces_with_keys(getattr(run, "state", None))
    if not workspaces:
        return 0
    if hub is None:
        from app.application.runners import get_runner_hub

        hub = get_runner_hub()
    removed = 0
    keys_to_clear: list[str] = []
    for state_key, runner_id, directory in workspaces:
        # nit: defense-in-depth validation before sending the path to the proxy
        if not _is_safe_workspace_dir(directory):
            logger.warning(
                "run %s: skipping workspace removal for unsafe dir %r on machine %s",
                run_id, directory, runner_id,
            )
            continue
        try:
            result = await hub.remove_workspace(runner_id, directory)
        except Exception as exc:  # noqa: BLE001 - offline, older proxy or refused: the machine's sweep is the fallback
            logger.info("run %s: workspace %s on machine %s kept: %s", run_id, directory, runner_id, exc)
            continue
        reason = result.get("reason")
        if result.get("removed") or reason == "absent":
            removed += 1
            keys_to_clear.append(state_key)
            if reason == "absent":
                logger.info("run %s: workspace %s on machine %s already absent", run_id, directory, runner_id)
            else:
                logger.info("run %s: workspace %s on machine %s removed", run_id, directory, runner_id)
        else:
            logger.info(
                "run %s: workspace %s on machine %s kept: %s", run_id, directory, runner_id, reason or "not removed"
            )
    # Clear successfully-handled keys from the run's state so a later cleanup
    # pass (e.g. server restart recovery) does not resend them.
    if keys_to_clear:
        try:
            unset = getattr(run_repository, "unset_state_keys", None)
            if callable(unset):
                # Atomic partial unset — does not race with concurrent full writes.
                await unset(run_id, keys_to_clear)
            else:
                # Fallback: re-read + write for repos without unset_state_keys.
                fresh = await run_repository.get(run_id)
                if fresh is not None and fresh.state:
                    keys_set = set(keys_to_clear)
                    fresh.state = {k: v for k, v in fresh.state.items() if k not in keys_set}
                    fresh.touch()
                    await run_repository.update(fresh)
        except Exception:  # noqa: BLE001 - state cleanup is optional; never block the caller
            logger.debug("run %s: could not clear workspace state keys", run_id, exc_info=True)
    return removed


def spawn_remove_run_workspaces(run_id: str, run_repository: Any, hub: Any = None) -> None:
    """Schedule ``remove_run_workspaces`` as a background asyncio task.

    Callers must use this instead of ``await remove_run_workspaces(...)`` so
    that network I/O to each machine does not block the finalization path.
    The task is kept in ``_background_tasks`` until it completes so it cannot
    be garbage-collected early.
    """
    task = asyncio.create_task(remove_run_workspaces(run_id, run_repository, hub))
    _background_tasks.add(task)

    def _on_done(t: asyncio.Task) -> None:
        _background_tasks.discard(t)
        if t.cancelled():
            return
        exc = t.exception()
        if exc is not None:
            logger.error("run %s: background workspace removal failed: %s", run_id, exc, exc_info=exc)

    task.add_done_callback(_on_done)
