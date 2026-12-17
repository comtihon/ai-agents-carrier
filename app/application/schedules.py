"""Distributed schedules: cron triggers and claimed periodic ticks across replicas.

Replaces the per-process APScheduler. Schedules live in MongoDB
(``schedules``, app.infrastructure.persistence.schedule_backend); every replica
runs ``ScheduleService`` and polls for due ones. A fire is claimed with a
compare-and-set on ``next_fire_at``, so each fire runs on exactly one replica,
whichever replicas are up. Saving, enabling or disabling a workflow rewrites
its schedules (``sync_workflow``), so no replica keeps firing a stale copy.

Two kinds:

* ``cron``: a 5-field expression in a named timezone (workflow ``cron`` steps).
* ``interval``: every N seconds (carrier's own sweepers, integration pollers).

Reusing it ("claimed periodic tick"), e.g. for an event poller step::

    from app.application.schedules import ScheduleFire, ScheduleSpec, register_step_schedule

    def poller_spec(workflow_id: str, step: dict) -> ScheduleSpec:
        return ScheduleSpec(
            id=f"gbrain_events:{workflow_id}:{step['id']}", kind="interval",
            handler="gbrain_events", interval_s=float(step.get("poll_interval_s", 60)),
            workflow_id=workflow_id, step_id=step["id"], payload={...},
        )

    register_step_schedule("gbrain_events", poller_spec)   # at import time

    async def poll(fire: ScheduleFire) -> str:
        cursor = fire.state.get("cursor")
        ...                                   # fetch, start runs (idempotent keys)
        await fire.save_state({"cursor": new_cursor})
        return "3 events"

    container.schedules.register_handler("gbrain_events", poll)   # at startup

The step's schedule is then created, rescheduled, enabled/disabled and removed
with its workflow, and each tick runs on one replica. A handler that dies
mid-fire is re-run by another replica with the same ``fire.fire_key``, so
handlers must be idempotent per fire (start runs with a ``trigger_message_id``
derived from the key or from the event, which the run index keeps unique).
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import random
from dataclasses import dataclass, field
from datetime import datetime, timedelta, timezone
from typing import Any, Awaitable, Callable

from app.domain.models.schedule import Schedule, ScheduleClaim, ScheduleSpec
from app.infrastructure.persistence.schedule_backend import ScheduleBackend

logger = logging.getLogger(__name__)

CRON_HANDLER = "workflow.cron"
_MAX_COALESCE_STEPS = 200_000


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


def _second(value: datetime) -> datetime:
    """Whole seconds, UTC: stored and compared exactly (BSON dates are ms)."""
    return value.astimezone(timezone.utc).replace(microsecond=0)


# ── step → schedule mappers ──────────────────────────────────────────────────

StepScheduleMapper = Callable[[str, dict[str, Any]], "ScheduleSpec | None"]
_step_mappers: dict[str, StepScheduleMapper] = {}


def register_step_schedule(step_type: str, mapper: StepScheduleMapper) -> None:
    """Make steps of *step_type* own a schedule; *mapper* builds it from (workflow_id, step).

    Returning None means the step has no (valid) schedule. The spec's
    ``enabled`` is ANDed with the workflow's own flag.
    """
    _step_mappers[step_type] = mapper


def _default_misfire_grace() -> float:
    from app.core.config import get_settings

    try:
        return float(get_settings().cron_misfire_grace_s)
    except Exception:
        return 300.0


def cron_step_schedule(workflow_id: str, step: dict[str, Any]) -> ScheduleSpec | None:
    """The schedule of a workflow ``cron`` step."""
    expr = str(step.get("schedule") or "").strip()
    if not expr:
        logger.warning("Cron step '%s' in workflow '%s' has no schedule — skipping", step.get("id"), workflow_id)
        return None
    misfire = str(step.get("misfire") or "skip")
    if misfire not in ("skip", "catch_up_once"):
        logger.warning(
            "Cron step '%s' in workflow '%s': unknown misfire policy %r, using 'skip'",
            step.get("id"), workflow_id, misfire,
        )
        misfire = "skip"
    try:
        max_pending = int(step.get("max_pending", 1))
    except (TypeError, ValueError):
        max_pending = 1
    try:
        grace = float(step["misfire_grace_s"]) if step.get("misfire_grace_s") is not None else _default_misfire_grace()
    except (TypeError, ValueError):
        grace = _default_misfire_grace()
    return ScheduleSpec(
        id=f"cron:{workflow_id}:{step['id']}",
        kind="cron",
        handler=CRON_HANDLER,
        cron=expr,
        timezone=str(step.get("timezone") or "UTC"),
        workflow_id=workflow_id,
        step_id=str(step["id"]),
        payload={"request_template": step.get("request_template", f"Scheduled run of {workflow_id}")},
        misfire=misfire,  # type: ignore[arg-type]
        misfire_grace_s=max(0.0, grace),
        max_pending=max(0, max_pending),
    )


register_step_schedule("cron", cron_step_schedule)


def workflow_schedule_specs(workflow_id: str, steps: list[dict[str, Any]], enabled: bool) -> list[ScheduleSpec]:
    """Every schedule the steps of a workflow define."""
    specs: list[ScheduleSpec] = []
    for step in steps:
        mapper = _step_mappers.get(str(step.get("type") or ""))
        if mapper is None or not step.get("id"):
            continue
        try:
            spec = mapper(workflow_id, step)
        except Exception:
            logger.exception("step '%s' of workflow '%s': building its schedule failed", step.get("id"), workflow_id)
            continue
        if spec is None:
            continue
        specs.append(spec.model_copy(update={"enabled": spec.enabled and enabled, "source": "workflow"}))
    return specs


# ── fire times ───────────────────────────────────────────────────────────────


def _cron_trigger(spec: ScheduleSpec) -> Any:
    from apscheduler.triggers.cron import CronTrigger

    tz = spec.timezone or "UTC"
    try:
        return CronTrigger.from_crontab(spec.cron or "", timezone=tz)
    except Exception:
        if tz == "UTC":
            raise
        logger.warning(
            "Schedule '%s' names unknown timezone %r — falling back to UTC", spec.id, tz,
        )
        return CronTrigger.from_crontab(spec.cron or "", timezone="UTC")


def next_fire_after(spec: ScheduleSpec, after: datetime) -> datetime | None:
    """The first fire time strictly after *after* (None: never, or invalid)."""
    if spec.kind == "interval":
        if not spec.interval_s or spec.interval_s <= 0:
            return None
        return _second(after + timedelta(seconds=max(1.0, spec.interval_s)))
    try:
        trigger = _cron_trigger(spec)
    except Exception:
        logger.exception("Schedule '%s': invalid cron expression %r", spec.id, spec.cron)
        return None
    nxt = trigger.get_next_fire_time(None, _second(after) + timedelta(seconds=1))
    return _second(nxt) if nxt is not None else None


# ── the service ──────────────────────────────────────────────────────────────


@dataclass
class ScheduleFire:
    """One claimed fire, handed to the schedule's handler."""

    schedule_id: str
    fire_at: datetime
    attempt: int
    workflow_id: str | None
    step_id: str | None
    payload: dict[str, Any]
    max_pending: int
    state: dict[str, Any] = field(default_factory=dict)
    _service: "ScheduleService | None" = field(default=None, repr=False)
    _owner_id: str = field(default="", repr=False)

    @property
    def fire_key(self) -> str:
        """Stable per fire: ``<schedule_id>:<fire time ISO>``; the same on a re-run."""
        return f"{self.schedule_id}:{self.fire_at.isoformat()}"

    async def save_state(self, state: dict[str, Any]) -> bool:
        """Persist handler state for the next fire (only while this fire is ours)."""
        if self._service is None:
            return False
        ok = await self._service.backend.save_state(self.schedule_id, self._owner_id, self.fire_at, state)
        if ok:
            self.state = dict(state)
        return ok


ScheduleHandler = Callable[[ScheduleFire], Awaitable["str | None"]]


class ScheduleSkip(Exception):
    """Raised by a handler that declines a fire on purpose (recorded, not an error)."""


class ScheduleService:
    """Polls for due schedules and runs each fire on exactly one replica."""

    def __init__(
        self,
        backend: ScheduleBackend,
        *,
        owner_id: str,
        poll_s: float = 5.0,
        claim_ttl_s: float = 120.0,
        max_attempts: int = 3,
        batch: int = 20,
    ) -> None:
        self.backend = backend
        self.owner_id = owner_id
        self.poll_s = poll_s
        self.claim_ttl_s = claim_ttl_s
        self.max_attempts = max_attempts
        self.batch = batch
        self._handlers: dict[str, ScheduleHandler] = {}
        self._loop_task: asyncio.Task | None = None
        self._fires: set[asyncio.Task] = set()

    # ── handlers and specs ───────────────────────────────────────────────────

    def register_handler(self, name: str, handler: ScheduleHandler) -> None:
        self._handlers[name] = handler

    def handlers(self) -> list[str]:
        return sorted(self._handlers)

    async def ensure(self, spec: ScheduleSpec, *, now: datetime | None = None) -> Schedule | None:
        """Create or update a schedule from its spec; idempotent across replicas.

        A new schedule first fires at its next time after now. When the times
        change, or the schedule is switched back on, it is rescheduled from
        now: a schedule that was off does not catch up on what it missed.
        """
        now = _second(now or _utcnow())
        current = await self.backend.get(spec.id)
        if current is None:
            if await self.backend.insert(spec, next_fire_after(spec, now), now):
                logger.info("schedule '%s' created (%s %s)", spec.id, spec.kind, spec.cron or spec.interval_s)
                return await self.backend.get(spec.id)
            current = await self.backend.get(spec.id)
            if current is None:
                return None
        retimed = current.timing_hash_ != spec.timing_hash()
        switched_on = spec.enabled and not current.enabled
        if retimed or switched_on:
            await self.backend.update_spec(
                spec, now, reschedule_to=next_fire_after(spec, now),
                expect_timing_hash=current.timing_hash_, expect_enabled=current.enabled,
            )
            logger.info("schedule '%s' %s", spec.id, "rescheduled" if retimed else "enabled")
        else:
            await self.backend.update_spec(spec, now)
        return await self.backend.get(spec.id)

    async def remove(self, schedule_id: str) -> None:
        await self.backend.delete(schedule_id)

    async def fire_soon(self, handler: str, *, state_match: dict[str, Any] | None = None, now: datetime | None = None) -> int:
        """Make *handler*'s schedules due now (e.g. an integration's wake push).

        Only moves fires forward: a schedule already due or in flight is left
        alone, and the next fire after this one keeps its usual spacing.
        Still claimed per fire, so it runs on one replica.
        """
        return await self.backend.fire_soon(handler, _second(now or _utcnow()), state_match)

    async def sync_workflow(self, workflow_id: str, steps: list[dict[str, Any]] | None, enabled: bool = True) -> None:
        """Make the stored schedules of *workflow_id* match its steps (None: deleted)."""
        specs = workflow_schedule_specs(workflow_id, steps or [], enabled) if steps is not None else []
        for spec in specs:
            await self.ensure(spec)
        removed = await self.backend.delete_workflow_schedules(workflow_id, {s.id for s in specs})
        if removed:
            logger.info("workflow '%s': %d schedule(s) removed", workflow_id, removed)

    async def prune_workflows(self, keep_workflow_ids: set[str]) -> None:
        removed = await self.backend.prune_workflow_schedules(keep_workflow_ids)
        if removed:
            logger.info("%d schedule(s) of deleted workflows removed", removed)

    # ── polling ──────────────────────────────────────────────────────────────

    def start(self) -> None:
        if self._loop_task is None or self._loop_task.done():
            self._loop_task = asyncio.create_task(self._loop(), name="schedules")

    @property
    def running(self) -> bool:
        return self._loop_task is not None and not self._loop_task.done()

    async def stop(self) -> None:
        if self._loop_task is not None:
            self._loop_task.cancel()
            with contextlib.suppress(asyncio.CancelledError, Exception):
                await self._loop_task
            self._loop_task = None
        # Fires in flight are cancelled; their claims run out and a peer
        # re-runs them (handlers are idempotent per fire).
        for task in list(self._fires):
            task.cancel()

    async def _loop(self) -> None:
        while True:
            try:
                await self.tick()
            except Exception:
                logger.exception("schedule poll failed")
            await asyncio.sleep(self.poll_s * (0.8 + 0.4 * random.random()))

    async def tick(self, now: datetime | None = None, *, wait: bool = False) -> list[ScheduleFire]:
        """Claim every due fire this replica can run and start it.

        Returns the fires claimed here. *wait*: await their handlers (tests).
        """
        now = _second(now or _utcnow())
        handlers = self.handlers()
        if not handlers:
            return []
        claimed: list[tuple[ScheduleFire, ScheduleHandler]] = []
        for schedule in await self.backend.list_due(now, handlers, self.batch):
            handler = self._handlers.get(schedule.handler)
            if handler is None:
                continue
            try:
                fire = await self._claim(schedule, now)
            except Exception:
                logger.exception("schedule '%s': claiming a fire failed", schedule.id)
                continue
            if fire is not None:
                claimed.append((fire, handler))
        tasks = []
        for fire, handler in claimed:
            task = asyncio.create_task(self._run_fire(fire, handler), name=f"schedule-{fire.schedule_id}")
            self._fires.add(task)
            task.add_done_callback(self._fires.discard)
            tasks.append(task)
        if wait and tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        return [f for f, _ in claimed]

    async def _claim(self, schedule: Schedule, now: datetime) -> ScheduleFire | None:
        until = now + timedelta(seconds=self.claim_ttl_s)
        if schedule.inflight is not None:
            stale = schedule.inflight
            if stale.attempt >= self.max_attempts:
                # Died this often mid-fire: give the fire up rather than loop.
                await self.backend.finish_fire(
                    schedule.id, stale.owner_id, stale.fire_at, "abandoned",
                    f"fire claimed {stale.attempt} times without finishing", now,
                )
                logger.error("schedule '%s': fire %s abandoned after %d attempts", schedule.id, stale.fire_at, stale.attempt)
                return None
            claim = await self.backend.reclaim_stale(schedule.id, stale, self.owner_id, until)
            if claim is None:
                return None
            logger.warning(
                "schedule '%s': re-running fire %s left by %s (attempt %d)",
                schedule.id, claim.fire_at.isoformat(), stale.owner_id, claim.attempt,
            )
            return self._fire(schedule, claim)

        expected = schedule.next_fire_at
        if expected is None:
            return None
        # Collapse missed fires into the latest one at or before now.
        fire_at = expected
        steps = 0
        if schedule.kind == "interval":
            new_next = next_fire_after(schedule, now)
        else:
            new_next = next_fire_after(schedule, fire_at)
            while new_next is not None and new_next <= now and steps < _MAX_COALESCE_STEPS:
                fire_at, new_next = new_next, next_fire_after(schedule, new_next)
                steps += 1
        if new_next is not None and new_next <= now:  # coalescing hit its cap
            new_next = next_fire_after(schedule, now)
        late_s = (now - fire_at).total_seconds()
        if late_s > schedule.misfire_grace_s and schedule.misfire == "skip":
            if await self.backend.claim_fire(schedule.id, expected, new_next, None, now, result="skipped: misfire"):
                logger.warning(
                    "schedule '%s': fire %s missed by %ds (misfire=skip); next at %s",
                    schedule.id, fire_at.isoformat(), int(late_s), new_next,
                )
            return None
        claim = ScheduleClaim(fire_at=fire_at, owner_id=self.owner_id, until=until)
        if not await self.backend.claim_fire(schedule.id, expected, new_next, claim, now):
            return None  # another replica claimed it
        if steps:
            logger.info("schedule '%s': %d missed fire(s) collapsed into %s", schedule.id, steps, fire_at.isoformat())
        return self._fire(schedule, claim)

    def _fire(self, schedule: Schedule, claim: ScheduleClaim) -> ScheduleFire:
        return ScheduleFire(
            schedule_id=schedule.id, fire_at=claim.fire_at, attempt=claim.attempt,
            workflow_id=schedule.workflow_id, step_id=schedule.step_id,
            payload=dict(schedule.payload), max_pending=schedule.max_pending,
            state=dict(schedule.state), _service=self, _owner_id=self.owner_id,
        )

    async def _run_fire(self, fire: ScheduleFire, handler: ScheduleHandler) -> None:
        renew = asyncio.create_task(self._renew(fire))
        result, error = "fired", None
        try:
            outcome = await handler(fire)
            if outcome:
                result = str(outcome)[:500]
        except ScheduleSkip as exc:
            result = f"skipped: {exc}"[:500]
        except asyncio.CancelledError:
            renew.cancel()
            raise
        except Exception as exc:
            logger.exception("schedule '%s': fire %s failed", fire.schedule_id, fire.fire_at.isoformat())
            result, error = "error", f"{type(exc).__name__}: {exc}"[:1000]
        finally:
            renew.cancel()
        try:
            await self.backend.finish_fire(fire.schedule_id, self.owner_id, fire.fire_at, result, error, _utcnow())
        except Exception:
            logger.warning("schedule '%s': recording the fire failed", fire.schedule_id, exc_info=True)

    async def _renew(self, fire: ScheduleFire) -> None:
        while True:
            await asyncio.sleep(max(1.0, self.claim_ttl_s / 3))
            until = _utcnow() + timedelta(seconds=self.claim_ttl_s)
            try:
                if not await self.backend.renew_claim(fire.schedule_id, self.owner_id, fire.fire_at, until):
                    logger.warning("schedule '%s': claim on fire %s lost", fire.schedule_id, fire.fire_at.isoformat())
                    return
            except Exception:
                logger.warning("schedule '%s': renewing the claim failed", fire.schedule_id, exc_info=True)
