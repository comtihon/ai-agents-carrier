"""carrier as gbrain's executor: the gbrain side of the executor contract.

gbrain (airteam fork, ``jobs.executor = external``) runs no workers, no
supervisor and no autopilot. carrier runs its maintenance instead, through
these MCP operations (``gbrain-carrier-plan/CONTRACT.md`` section 1):

* ``list_maintenance_phases`` — what there is to run;
* ``run_maintenance`` — one bounded, resumable batch of an inline phase;
* ``plan_maintenance`` / ``submit_maintenance_result`` — the items of an
  agentic phase, worked on by carrier's agents;
* ``list_events`` — gbrain's outbox (source changed, ingest received, …).

This module holds what the ``gbrain_*`` steps and the ``gbrain_events``
poller share: which operations a workflow may call, which brain a step
reaches, and the batch loop of ``gbrain_maintenance``.
"""
from __future__ import annotations

import asyncio
import hashlib
import logging
from dataclasses import dataclass, field
from typing import Any, Awaitable, Callable

from app.infrastructure.brain.gbrain_client import GbrainError, GbrainToolError

logger = logging.getLogger(__name__)

INTEGRATION = "gbrain"

# The executor contract's operations.
EXECUTOR_OPERATIONS: tuple[str, ...] = (
    "list_maintenance_phases",
    "run_maintenance",
    "plan_maintenance",
    "submit_maintenance_result",
    "list_events",
)
# Read-only gbrain operations a workflow may use to look things up.
READ_OPERATIONS: tuple[str, ...] = (
    "get_brain_health",
    "search",
    "query",
    "get_page",
    "list_pages",
    "recall",
    "get_backlinks",
    "get_links",
    "get_tags",
    "get_timeline",
    "find_orphans",
    "sources_list",
    "sources_status",
    "whoami",
)
DEFAULT_CALL_OPERATIONS: tuple[str, ...] = EXECUTOR_OPERATIONS + READ_OPERATIONS

# Step types that need the gbrain integration (CONTRACT.md section 2).
STEP_TYPES: frozenset[str] = frozenset({"gbrain_maintenance", "gbrain_call", "gbrain_events", "gbrain_next_item"})
TRIGGER_TYPE = "gbrain_events"
EVENT_TYPES: tuple[str, ...] = (
    "source_changed", "ingest_received", "github_webhook", "facts_pending", "embed_backlog",
)

# gbrain_maintenance: retries of one batch while gbrain's cycle lock is held,
# and the longest wait between them.
MAX_BUSY_RETRIES = 20
MAX_BUSY_WAIT_SECONDS = 60.0
DEFAULT_MAX_BATCHES = 50


class GbrainStepError(ValueError):
    """A gbrain step cannot run as configured. The message names the step."""


def allowed_operations(settings: Any) -> frozenset[str]:
    """What ``gbrain_call`` steps may call: ``GBRAIN_CALL_OPERATIONS``, else the default."""
    configured = list(getattr(settings, "gbrain_call_operations", None) or [])
    return frozenset(configured or DEFAULT_CALL_OPERATIONS)


def uses_gbrain(steps: Any) -> bool:
    """Whether a step list contains a gbrain step type."""
    return any(isinstance(s, dict) and s.get("type") in STEP_TYPES for s in (steps or []))


async def resolve_brain(integration: Any, workflow_team_id: str | None, brain_ref: Any) -> Any:
    """The brain a gbrain step of a workflow of *workflow_team_id* reaches.

    *brain_ref* omitted (or ``"team"``): the workflow's team brain, else the
    global one, as agents get it. ``"global"``: the global brain. A team id:
    only the workflow's own; a workflow can never reach another team's brain.
    Raises :class:`GbrainStepError` when that brain is not configured.
    """
    if integration is None:
        raise GbrainStepError("the gbrain integration is not available on this carrier")
    ref = str(brain_ref or "").strip()
    if ref in ("", "team"):
        brain = await integration.resolve(workflow_team_id)
    elif ref == "global":
        brain = integration
    elif workflow_team_id and ref == workflow_team_id:
        brain = await integration.team(ref)
    else:
        raise GbrainStepError(
            f"brain '{ref}' is not this workflow's: use 'team' (default), 'global' or the workflow's team id"
        )
    if await brain.safe_config() is None:
        raise GbrainStepError(f"gbrain brain '{brain.brain_id}' is not configured")
    return brain


def idempotency_key(*parts: Any) -> str:
    """A stable key for a call carrier may repeat (a resumed or retried run)."""
    raw = "|".join(str(p) for p in parts)
    return "carrier-" + hashlib.sha256(raw.encode("utf-8")).hexdigest()[:40]


@dataclass
class MaintenanceOutcome:
    phase: str
    done: bool = False
    batches: int = 0
    cursor: str | None = None
    stats: dict[str, int] = field(default_factory=lambda: {"processed": 0, "written": 0, "skipped": 0, "errors": 0})
    spent_usd: float = 0.0
    busy_waits: int = 0
    stopped: str | None = None  # why it stopped before done: max_batches | max_usd

    def as_dict(self) -> dict[str, Any]:
        return {
            "phase": self.phase, "done": self.done, "batches": self.batches, "cursor": self.cursor,
            "stats": dict(self.stats), "spent_usd": round(self.spent_usd, 6),
            "busy_waits": self.busy_waits, "stopped": self.stopped,
        }


async def run_maintenance_until_done(
    call: Callable[[str, dict[str, Any]], Awaitable[Any]],
    *,
    phase: str,
    key_prefix: str,
    source_id: str | None = None,
    cursor: str | None = None,
    max_items: int | None = None,
    max_usd_per_batch: float | None = None,
    max_usd: float | None = None,
    max_batches: int = DEFAULT_MAX_BATCHES,
    until_done: bool = True,
    dry_run: bool = False,
    sleep: Callable[[float], Awaitable[None]] = asyncio.sleep,
) -> MaintenanceOutcome:
    """Call ``run_maintenance`` until gbrain says *done* (or a cap is hit).

    Each batch carries an idempotency key derived from *key_prefix* and its
    cursor, so a resumed run repeats a batch without redoing its work.
    ``maintenance_busy`` waits ``retry_after_ms`` (capped) and retries the same
    batch. *max_usd* caps the whole step: no batch starts once it is spent.
    """
    out = MaintenanceOutcome(phase=phase, cursor=cursor)
    busy = 0
    while out.batches < max(1, max_batches):
        if max_usd is not None and out.spent_usd >= max_usd:
            out.stopped = "max_usd"
            break
        per_batch = max_usd_per_batch
        if max_usd is not None:
            left = max(0.0, max_usd - out.spent_usd)
            per_batch = left if per_batch is None else min(per_batch, left)
        args: dict[str, Any] = {
            "phase": phase, "source_id": source_id, "cursor": out.cursor, "max_items": max_items,
            "max_usd": per_batch, "dry_run": dry_run or None,
            "idempotency_key": idempotency_key(key_prefix, phase, source_id or "", out.cursor or ""),
        }
        try:
            result = await call("run_maintenance", args)
        except GbrainToolError as exc:
            if exc.code != "maintenance_busy" or busy >= MAX_BUSY_RETRIES:
                raise
            busy += 1
            out.busy_waits += 1
            wait_ms = exc.data.get("retry_after_ms") or 5000
            try:
                wait = min(MAX_BUSY_WAIT_SECONDS, max(0.5, float(wait_ms) / 1000.0))
            except (TypeError, ValueError):
                wait = 5.0
            logger.info("gbrain maintenance %s busy; retrying in %.1fs", phase, wait)
            await sleep(wait)
            continue
        busy = 0
        if not isinstance(result, dict):
            raise GbrainError(f"run_maintenance answered {type(result).__name__}, not an object")
        out.batches += 1
        stats = result.get("stats") or {}
        for k in out.stats:
            try:
                out.stats[k] += int(stats.get(k) or 0)
            except (TypeError, ValueError):
                pass
        try:
            out.spent_usd += float(result.get("spent_usd") or 0.0)
        except (TypeError, ValueError):
            pass
        out.cursor = result.get("next_cursor")
        out.done = bool(result.get("done"))
        if out.done or not until_done:
            break
        if not out.cursor:
            # Not done, but nothing to resume from: gbrain will start over,
            # which would loop. Stop and let the next run pick it up.
            out.stopped = "no_cursor"
            break
    else:
        out.stopped = "max_batches"
    return out
