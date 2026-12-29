"""Workflow-level ``on_finish`` steps: clean-up that runs once when a run ends.

A workflow may declare, next to ``steps``::

    on_finish:
      - id: release_claim
        type: github
        operation: remove_labels
        labels: [carrier-fixing]
        when: run_status != "completed" or not approved
      - id: explain
        type: github
        operation: comment
        text: "carrier stopped ({run_status}): {run_error}"
        when: run_status != "completed"
      - id: alert
        type: slack
        action: post
        channel: C0123456789
        text: "run {run_id} ended {run_status} at step {failed_step}: {run_error}"
        when: run_status == "failed"

These steps run **once**, after the run reached a terminal status
(``completed``, ``failed``, ``cancelled``, ``rejected``), also when the graph
halted because a step failed, the run was terminated by a user or a rejection
ended it. They see the run's final state plus:

* ``run_status``: the terminal status;
* ``run_error``: the run's error ("" when there is none);
* ``failed_step``: the step that failed, if any ("" otherwise);
* ``run_id`` and ``workflow_id``.

``when`` is a condition like a route's (a state key, ``!key`` or a Python
expression over state; a key that is not set reads as ``None``); without it
the step always runs. Every step runs
even when an earlier one failed; a failure is logged and recorded, it never
changes the run's status. What happened is stored in the run's state under
``_on_finish`` (``{status, steps: {<id>: {status, error?}}}``), which is also
the "already done" marker: the steps run at most once per run.

Only steps that do not wait for anyone may be used (see
:data:`ON_FINISH_STEP_TYPES`): the run is over, nothing can resume it.
"""
from __future__ import annotations

import contextlib
import contextvars
import logging
from collections.abc import Iterator
from datetime import datetime, timezone
from typing import Any

logger = logging.getLogger(__name__)

ON_FINISH_STEP_TYPES = ("github", "sentry", "slack", "http_call", "pubsub_publish", "python", "storage")
TERMINAL_STATUSES = ("completed", "failed", "cancelled", "rejected")
DONE_KEY = "_on_finish"

_deferred: contextvars.ContextVar[bool] = contextvars.ContextVar("on_finish_deferred", default=False)


class OnFinishConfigError(ValueError):
    """An ``on_finish`` section that cannot run."""


def validate_on_finish(raw: Any, graph_id: str, step_ids: set[str]) -> list[dict[str, Any]]:
    """The ``on_finish`` steps of a workflow definition, checked; [] when absent."""
    if raw in (None, "", []):
        return []
    if not isinstance(raw, list):
        raise OnFinishConfigError(f"workflow '{graph_id}': on_finish must be a list of steps")
    steps: list[dict[str, Any]] = []
    seen: set[str] = set()
    for i, item in enumerate(raw):
        if not isinstance(item, dict):
            raise OnFinishConfigError(f"workflow '{graph_id}': on_finish[{i}] is not a step")
        sid = str(item.get("id") or "").strip()
        if not sid:
            raise OnFinishConfigError(f"workflow '{graph_id}': on_finish[{i}] needs an id")
        if sid in seen or sid in step_ids:
            raise OnFinishConfigError(
                f"workflow '{graph_id}': on_finish step id '{sid}' is used twice (ids are shared with steps)"
            )
        seen.add(sid)
        stype = item.get("type")
        if stype not in ON_FINISH_STEP_TYPES:
            raise OnFinishConfigError(
                f"workflow '{graph_id}': on_finish step '{sid}' has type {stype!r}; "
                f"on_finish allows {', '.join(ON_FINISH_STEP_TYPES)}"
            )
        steps.append({**item, "id": sid})
    return steps


@contextlib.contextmanager
def deferred() -> Iterator[None]:
    """Inside this block a run reaching its end does not run ``on_finish``.

    For callers that settle the final status only after the graph ended (a
    rejection turns ``completed`` into ``rejected``): they call
    :func:`run_on_finish` themselves once the status is final.
    """
    token = _deferred.set(True)
    try:
        yield
    finally:
        _deferred.reset(token)


def finish_state(run: Any) -> dict[str, Any]:
    """The state ``on_finish`` steps see: the final state plus the run's outcome."""
    state = dict(run.state) if isinstance(run.state, dict) else {}
    failed = state.get("__failed_step__")
    error = state.get("error")
    # The run is over: the fail-fast sentinels must not abort clean-up steps.
    state.pop("__failed_step__", None)
    state.pop("__step_error__", None)
    state.update(
        run_status=run.status,
        run_error="" if error in (None, "") else str(error),
        failed_step=failed if isinstance(failed, str) else "",
        run_id=run.id,
        workflow_id=run.graph_id,
    )
    return state


async def run_on_finish(runner: Any, run: Any, run_repository: Any, *, force: bool = False) -> dict[str, Any] | None:
    """Run *runner*'s ``on_finish`` steps for *run* if it ended and they did not run yet.

    Returns the record stored under ``_on_finish``, or None when nothing ran.
    Never raises (except cancellation): clean-up must not turn into a second failure.
    """
    if _deferred.get() and not force:
        return None
    steps = getattr(runner, "on_finish_steps", None)
    if not isinstance(steps, list) or not steps or run is None or run.status not in TERMINAL_STATUSES:
        return None
    if isinstance(run.state, dict) and run.state.get(DONE_KEY):
        return None
    from app.infrastructure.orchestration.yaml_graph import eval_condition, soft_failure_of

    graph_id = getattr(runner, "id", run.graph_id)
    record: dict[str, Any] = {
        "status": run.status,
        "started_at": datetime.now(timezone.utc).isoformat(),
        "steps": {},
    }
    state = finish_state(run)
    # Marked first: a crash in the middle must not run the clean-up twice.
    await _save(run, run_repository, record)
    logger.info("run %s (%s): %s, running %d on_finish step(s)", run.id, graph_id, run.status, len(steps))
    for step in steps:
        sid = step["id"]
        when = step.get("when")
        if when not in (None, "") and not eval_condition(
            str(when), state, graph_id=graph_id, source_id=f"on_finish:{sid}", missing_as_none=True,
        ):
            record["steps"][sid] = {"status": "skipped"}
            continue
        # When the run was cancelled because its PR was closed/merged, skip
        # github comment steps automatically — the PR is gone or merged and
        # carrier should not post noise.  Label-removal steps still run so
        # any claim label is released.  Deployed definitions do not need to
        # add `when: not _pr_closed_cancel` to their explain step; it is
        # still supported for backwards compatibility.
        if (
            state.get("_pr_closed_cancel")
            and step.get("type") == "github"
            and step.get("operation") == "comment"
        ):
            record["steps"][sid] = {"status": "skipped"}
            logger.info(
                "run %s (%s): on_finish step '%s' skipped (PR closed/merged — no comment posted)",
                run.id, graph_id, sid,
            )
            continue
        try:
            result = await runner.on_finish_node(step)(state)
        except Exception as exc:  # noqa: BLE001 - recorded, the other steps still run
            logger.warning("run %s (%s): on_finish step '%s' failed: %s", run.id, graph_id, sid, exc)
            record["steps"][sid] = {"status": "failed", "error": f"{type(exc).__name__}: {exc}"[:2000]}
            continue
        soft = soft_failure_of(result, sid)
        if isinstance(result, dict):
            state.update({k: v for k, v in result.items() if k not in ("__step_error__", "__failed_step__")})
        if soft is not None:
            logger.warning("run %s (%s): on_finish step '%s' failed: %s", run.id, graph_id, sid, soft)
            record["steps"][sid] = {"status": "failed", "error": soft[:2000]}
        else:
            record["steps"][sid] = {"status": "finished"}
    record["finished_at"] = datetime.now(timezone.utc).isoformat()
    await _save(run, run_repository, record)
    return record


async def _save(run: Any, run_repository: Any, record: dict[str, Any]) -> None:
    run.state = {**(run.state if isinstance(run.state, dict) else {}), DONE_KEY: dict(record)}
    if run_repository is None:
        return
    try:
        run.touch()
        await run_repository.update(run)
    except Exception:  # noqa: BLE001 - the clean-up goes on; the marker is in memory
        logger.warning("run %s: could not persist the on_finish record", run.id, exc_info=True)
