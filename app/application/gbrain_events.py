"""``gbrain_events`` triggers: gbrain's outbox starts carrier runs.

gbrain (executor mode ``external``) writes its internal work signals —
source changed, ingest received, facts pending, embedding backlog … — to an
outbox it serves through ``list_events``. Each ``gbrain_events`` step owns an
``interval`` schedule (app.application.schedules, handler ``gbrain_events``),
created, retimed, switched on/off and removed with its workflow. Each tick is
claimed by one replica; the step's cursor lives in the schedule's ``state``
and every event starts one run with
``trigger_message_id = "gbrain:" + idempotency_key``, so an event never starts
the same workflow twice, even when a fire is re-run after a replica died.

gbrain may also push a signed *wake* (``POST /api/v1/integrations/gbrain/wake``):
it only brings the brain's trigger schedules forward to now
(``ScheduleService.fire_soon``). It never carries work, so a forged or
replayed one could at most cause an early poll — and it is refused anyway
(HMAC over ``ts.nonce.body``, 300 s window, single-use nonce).

A trigger with no saved cursor starts from the outbox's end
(``start_from: latest``, the default): enabling a workflow does not replay a
week of events. ``start_from: earliest`` replays what gbrain still keeps.
"""
from __future__ import annotations

import hashlib
import hmac
import json
import logging
from dataclasses import dataclass
from typing import Any, Awaitable, Callable

from app.application.schedules import ScheduleFire, ScheduleSkip, register_step_schedule
from app.domain.models.schedule import ScheduleSpec
from app.infrastructure.brain.executor import TRIGGER_TYPE, GbrainStepError, resolve_brain
from app.infrastructure.brain.gbrain_client import GbrainError

logger = logging.getLogger(__name__)

HANDLER = "gbrain_events"
PAGE_LIMIT = 100
# Pages read per trigger and fire; the rest waits for the next fire.
MAX_PAGES_PER_FIRE = 10
DEFAULT_POLL_INTERVAL_S = 60.0
MIN_POLL_INTERVAL_S = 5.0
WAKE_WINDOW_SECONDS = 300
# Nonces are remembered a little longer than a timestamp stays acceptable.
NONCE_TTL_SECONDS = 2 * WAKE_WINDOW_SECONDS

StartRun = Callable[[str, str, dict, dict, str | None], Awaitable[str | None]]
# The workflow a fire belongs to (id, team_id, enabled, steps), or None.
LoadWorkflow = Callable[[str], Awaitable[Any]]
# Bring the trigger schedules of one brain forward: how many moved.
WakeBrain = Callable[[str], Awaitable[int]]


def poll_interval(step: dict[str, Any]) -> float:
    try:
        return max(MIN_POLL_INTERVAL_S, float(step.get("poll_interval_s") or DEFAULT_POLL_INTERVAL_S))
    except (TypeError, ValueError):
        return DEFAULT_POLL_INTERVAL_S


def gbrain_events_schedule(workflow_id: str, step: dict[str, Any]) -> ScheduleSpec:
    """The schedule of a ``gbrain_events`` step: poll every ``poll_interval_s``.

    ``max_pending=0``: the poller is not capped by the runs it starts (they
    are deduped per event). A missed tick is simply the next poll, so
    ``catch_up_once`` with no grace: polling late beats skipping.
    """
    return ScheduleSpec(
        id=f"{HANDLER}:{workflow_id}:{step['id']}",
        kind="interval",
        handler=HANDLER,
        interval_s=poll_interval(step),
        workflow_id=workflow_id,
        step_id=str(step["id"]),
        payload={"start_from": str(step.get("start_from") or "latest")},
        misfire="catch_up_once",
        misfire_grace_s=0.0,
        max_pending=0,
    )


register_step_schedule(TRIGGER_TYPE, gbrain_events_schedule)


def request_text(event: dict[str, Any]) -> str:
    source = event.get("source_id")
    return f"gbrain event {event.get('type') or '?'}" + (f" (source {source})" if source else "")


class GbrainEventsPoller:
    """The ``gbrain_events`` schedule handler: one poll of one trigger per fire."""

    def __init__(self, *, load_workflow: LoadWorkflow, integration: Any, start_run: StartRun) -> None:
        self._load = load_workflow
        self._integration = integration
        self._start_run = start_run

    async def __call__(self, fire: ScheduleFire) -> str:
        if self._integration is None:
            raise ScheduleSkip("the gbrain integration is not available")
        workflow_id, step_id = fire.workflow_id or "", fire.step_id or ""
        workflow = await self._load(workflow_id)
        if workflow is None:
            raise ScheduleSkip(f"workflow '{workflow_id}' not found")
        if not getattr(workflow, "enabled", True):
            raise ScheduleSkip(f"workflow '{workflow_id}' is disabled")
        step = next(
            (s for s in (getattr(workflow, "steps", None) or []) if s.get("id") == step_id and s.get("type") == TRIGGER_TYPE),
            None,
        )
        if step is None:
            raise ScheduleSkip(f"workflow '{workflow_id}' has no gbrain_events step '{step_id}'")
        started = await self.poll(workflow, step, fire.state, fire.save_state)
        return f"{started} run(s) started"

    async def poll(
        self,
        workflow: Any,
        step: dict[str, Any],
        state: dict[str, Any],
        save: Callable[[dict[str, Any]], Awaitable[bool]],
    ) -> int:
        """Read new events after the saved cursor and start a run per event.

        The cursor is saved after every event, so a fire re-run by another
        replica resumes where this one stopped (and dedup covers the rest).
        """
        workflow_id, step_id = workflow.id, step["id"]
        try:
            brain = await resolve_brain(self._integration, getattr(workflow, "team_id", None), step.get("brain"))
        except GbrainStepError as exc:
            raise ScheduleSkip(str(exc)) from exc
        client = await brain.client()
        cursor: str | None = state.get("cursor")
        initialized = bool(state.get("initialized", False))
        if not state and str(step.get("start_from") or "latest") == "earliest":
            initialized = True
        types = [str(t) for t in (step.get("types") or []) if t]

        async def persist() -> bool:
            return await save({"cursor": cursor, "initialized": initialized, "brain_id": brain.brain_id})

        started = 0
        try:
            for _ in range(MAX_PAGES_PER_FIRE):
                page = await client.call_tool("list_events", {
                    "after": cursor, "limit": PAGE_LIMIT, "types": types or None,
                })
                events = (page or {}).get("events") if isinstance(page, dict) else None
                events = [e for e in (events or []) if isinstance(e, dict)]
                next_cursor = page.get("next_cursor") if isinstance(page, dict) else None
                if not initialized:
                    # Skipping to the end: these events predate the trigger.
                    cursor = next_cursor or (events[-1].get("cursor") if events else cursor)
                    if not events or not next_cursor:
                        initialized = True
                        break
                    continue
                for event in events:
                    if not types or event.get("type") in types:
                        started += await self._start(workflow_id, step, brain.brain_id, event)
                    cursor = event.get("cursor") or cursor
                    if not await persist():
                        # The claim on this fire is gone: another replica has it.
                        logger.warning("gbrain_events: workflow '%s' step '%s': fire lost, stopping", workflow_id, step_id)
                        return started
                if next_cursor:
                    cursor = next_cursor
                if not events or not next_cursor or len(events) < PAGE_LIMIT:
                    break
        except GbrainError as exc:
            logger.warning("gbrain_events: workflow '%s' step '%s': list_events failed: %s", workflow_id, step_id, exc)
            await persist()
            raise
        await persist()
        return started

    async def _start(self, workflow_id: str, step: dict[str, Any], brain_id: str, event: dict[str, Any]) -> int:
        key = str(event.get("idempotency_key") or event.get("id") or "").strip()
        if not key:
            logger.warning("gbrain_events: event without id or idempotency_key skipped (workflow '%s')", workflow_id)
            return 0
        trigger_info = {
            "source": "gbrain",
            "type": event.get("type"),
            "event_id": event.get("id"),
            "brain": brain_id,
            "step_id": step["id"],
        }
        run_id = await self._start_run(
            workflow_id, request_text(event), event, trigger_info, f"gbrain:{key}",
        )
        if run_id is not None:
            logger.info(
                "gbrain_events started run %s of workflow '%s' (event %s %s)",
                run_id, workflow_id, event.get("type"), event.get("id"),
            )
            return 1
        return 0


# ── signed wake push ─────────────────────────────────────────────────────────


class WakeRejected(Exception):
    def __init__(self, detail: str, status_code: int = 401) -> None:
        super().__init__(detail)
        self.detail = detail
        self.status_code = status_code


@dataclass(frozen=True)
class WakeHeaders:
    timestamp: str | None
    nonce: str | None
    signature: str | None


def sign_wake(secret: str, timestamp: str, nonce: str, body: bytes) -> str:
    """Hex HMAC-SHA256 over ``ts.nonce.body`` (CONTRACT.md section 1)."""
    message = timestamp.encode("utf-8") + b"." + nonce.encode("utf-8") + b"." + body
    return hmac.new(secret.encode("utf-8"), message, hashlib.sha256).hexdigest()


async def accept_wake(
    *,
    integration: Any,
    wake: WakeBrain | None,
    nonce_store: Any,
    headers: WakeHeaders,
    body: bytes,
    now: float | None = None,
) -> dict[str, Any]:
    """Verify a wake push and make its brain's triggers due. Raises :class:`WakeRejected`."""
    import time

    if integration is None:
        raise WakeRejected("the gbrain integration is not available on this carrier", 503)
    ts, nonce, signature = headers.timestamp, headers.nonce, headers.signature
    if not ts or not nonce or not signature:
        raise WakeRejected("missing X-Gbrain-Timestamp, X-Gbrain-Nonce or X-Gbrain-Signature")
    if len(nonce) > 128:
        raise WakeRejected("X-Gbrain-Nonce is too long")
    try:
        stamp = float(ts)
    except ValueError:
        raise WakeRejected("X-Gbrain-Timestamp is not a number of seconds") from None
    current = time.time() if now is None else now
    if abs(current - stamp) > WAKE_WINDOW_SECONDS:
        raise WakeRejected("X-Gbrain-Timestamp is outside the 300 s window")
    try:
        payload = json.loads(body or b"{}")
    except ValueError:
        raise WakeRejected("body is not JSON", 400) from None
    if not isinstance(payload, dict):
        raise WakeRejected("body must be a JSON object", 400)
    brain_id = str(payload.get("brain_id") or "global").strip()
    if brain_id == "global":
        brain = integration
    else:
        brain = await integration.team(brain_id)
    secret = await brain.wake_secret()
    if not secret:
        # The same answer as a bad signature: do not reveal which brains exist.
        raise WakeRejected("invalid wake signature")
    expected = sign_wake(secret, ts, nonce, body)
    if not hmac.compare_digest(expected, signature.strip().lower()):
        raise WakeRejected("invalid wake signature")
    if nonce_store is not None and not await nonce_store.claim(f"wake:{brain_id}:{nonce}", NONCE_TTL_SECONDS):
        raise WakeRejected("X-Gbrain-Nonce was already used")
    due = await wake(brain_id) if wake is not None else 0
    logger.info("gbrain wake for brain %s: %d trigger(s) due now", brain_id, due)
    return {"accepted": True, "brain_id": brain_id, "triggers": due}
