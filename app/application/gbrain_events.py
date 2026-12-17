"""``gbrain_events`` triggers: gbrain's outbox starts carrier runs.

gbrain (executor mode ``external``) writes its internal work signals —
source changed, ingest received, facts pending, embedding backlog … — to an
outbox it serves through ``list_events``. Each enabled workflow with a
``gbrain_events`` step polls it with its own cursor (persisted per workflow
and trigger) and starts one run per event, with
``trigger_message_id = "gbrain:" + idempotency_key`` so an event never starts
the same workflow twice, whichever replica sees it.

Polling runs on one replica at a time behind a :class:`PeriodicTick`. gbrain
may also push a signed *wake* (``POST /api/v1/integrations/gbrain/wake``):
it only makes the brain's triggers due now. It never carries work, so a
forged or replayed one could at most cause an early poll — and it is refused
anyway (HMAC over ``ts.nonce.body``, 300 s window, single-use nonce).

A trigger with no saved cursor starts from the outbox's end
(``start_from: latest``, the default): enabling a workflow does not replay a
week of events. ``start_from: earliest`` replays what gbrain still keeps.
"""
from __future__ import annotations

import datetime as dt
import hashlib
import hmac
import json
import logging
from dataclasses import dataclass
from typing import Any, Awaitable, Callable

from app.infrastructure.brain.executor import TRIGGER_TYPE, GbrainStepError, resolve_brain
from app.infrastructure.brain.gbrain_client import GbrainError

logger = logging.getLogger(__name__)

PAGE_LIMIT = 100
# Pages read per trigger and tick; the rest waits for the next tick.
MAX_PAGES_PER_TICK = 10
DEFAULT_POLL_INTERVAL_S = 60.0
MIN_POLL_INTERVAL_S = 5.0
WAKE_WINDOW_SECONDS = 300
# Nonces are remembered a little longer than a timestamp stays acceptable.
NONCE_TTL_SECONDS = 2 * WAKE_WINDOW_SECONDS

StartRun = Callable[[str, str, dict, dict, str | None], Awaitable[str | None]]


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def _aware(value: Any) -> dt.datetime | None:
    if not isinstance(value, dt.datetime):
        return None
    return value if value.tzinfo else value.replace(tzinfo=dt.timezone.utc)


def poll_interval(step: dict[str, Any]) -> float:
    try:
        return max(MIN_POLL_INTERVAL_S, float(step.get("poll_interval_s") or DEFAULT_POLL_INTERVAL_S))
    except (TypeError, ValueError):
        return DEFAULT_POLL_INTERVAL_S


def request_text(event: dict[str, Any]) -> str:
    source = event.get("source_id")
    return f"gbrain event {event.get('type') or '?'}" + (f" (source {source})" if source else "")


class GbrainEventsPoller:
    """Polls gbrain's outbox for every enabled workflow with a ``gbrain_events`` step."""

    def __init__(
        self,
        *,
        runners: Callable[[], list[Any]],
        integration: Any,
        state_store: Any,
        start_run: StartRun,
        clock: Callable[[], dt.datetime] = _now,
    ) -> None:
        self._runners = runners
        self._integration = integration
        self._store = state_store
        self._start_run = start_run
        self._clock = clock

    async def tick(self) -> int:
        """Poll every due trigger once. How many runs were started."""
        if self._integration is None:
            return 0
        started = 0
        for runner in self._runners():
            if not getattr(runner, "enabled", True):
                continue
            for step in runner.steps:
                if step.get("type") != TRIGGER_TYPE:
                    continue
                try:
                    started += await self.poll(runner, step)
                except Exception:  # noqa: BLE001 - one trigger must not stop the others
                    logger.exception("gbrain_events: polling workflow '%s' step '%s' failed", runner.id, step.get("id"))
        return started

    async def poll(self, runner: Any, step: dict[str, Any], *, force: bool = False) -> int:
        workflow_id, step_id = runner.id, step["id"]
        now = self._clock()
        state = await self._store.get(workflow_id, step_id) or {}
        last = _aware(state.get("last_polled_at"))
        wake = _aware(state.get("wake_requested_at"))
        due = force or last is None or (now - last).total_seconds() >= poll_interval(step) or (
            wake is not None and wake > last
        )
        if not due:
            return 0
        try:
            brain = await resolve_brain(self._integration, getattr(runner, "team_id", None), step.get("brain"))
        except GbrainStepError as exc:
            logger.warning("gbrain_events: workflow '%s' step '%s': %s", workflow_id, step_id, exc)
            await self._store.save(
                workflow_id, step_id, brain_id=state.get("brain_id") or "global",
                cursor=state.get("cursor"), polled_at=now, initialized=bool(state.get("initialized", False)),
            )
            return 0
        client = await brain.client()
        cursor: str | None = state.get("cursor")
        initialized = bool(state.get("initialized", False))
        start_from = str(step.get("start_from") or "latest")
        if not state and start_from == "earliest":
            initialized = True
        types = [str(t) for t in (step.get("types") or []) if t]
        started = 0
        try:
            for _ in range(MAX_PAGES_PER_TICK):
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
                    await self._store.save(
                        workflow_id, step_id, brain_id=brain.brain_id, cursor=cursor, polled_at=now,
                    )
                if next_cursor:
                    cursor = next_cursor
                if not events or not next_cursor or len(events) < PAGE_LIMIT:
                    break
        except GbrainError as exc:
            logger.warning("gbrain_events: workflow '%s' step '%s': list_events failed: %s", workflow_id, step_id, exc)
        await self._store.save(
            workflow_id, step_id, brain_id=brain.brain_id, cursor=cursor, polled_at=now, initialized=initialized,
        )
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
    state_store: Any,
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
    due = await state_store.request_wake(brain_id) if state_store is not None else 0
    logger.info("gbrain wake for brain %s: %d trigger(s) due now", brain_id, due)
    return {"accepted": True, "brain_id": brain_id, "triggers": due}
