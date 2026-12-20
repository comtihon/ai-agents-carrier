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
"""
from __future__ import annotations

import logging
from typing import Any

logger = logging.getLogger(__name__)

STATE_PREFIX = "_runner_workspace_"


def workspace_state_key(step_id: str) -> str:
    """The run.state key that records the runner directory of step *step_id*."""
    return f"{STATE_PREFIX}{step_id}"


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


async def remove_run_workspaces(run_id: str, run_repository: Any, hub: Any = None) -> int:
    """Ask the machines that ran *run_id*'s steps to delete its directories; the number removed."""
    if run_repository is None:
        return 0
    try:
        run = await run_repository.get(run_id)
    except Exception:  # noqa: BLE001 - clean-up must not fail the caller
        logger.debug("run %s: could not load the run to remove its runner workspaces", run_id, exc_info=True)
        return 0
    workspaces = recorded_workspaces(getattr(run, "state", None))
    if not workspaces:
        return 0
    if hub is None:
        from app.application.runners import get_runner_hub

        hub = get_runner_hub()
    removed = 0
    for runner_id, directory in workspaces:
        try:
            result = await hub.remove_workspace(runner_id, directory)
        except Exception as exc:  # noqa: BLE001 - offline, older proxy or refused: the machine's sweep is the fallback
            logger.info("run %s: workspace %s on machine %s kept: %s", run_id, directory, runner_id, exc)
            continue
        if result.get("removed"):
            removed += 1
            logger.info("run %s: workspace %s on machine %s removed", run_id, directory, runner_id)
        else:
            logger.info(
                "run %s: workspace %s on machine %s kept: %s", run_id, directory, runner_id, result.get("reason") or "not removed"
            )
    return removed
