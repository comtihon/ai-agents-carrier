"""Instance takeover: the newest carrier process serves, older ones hand over.

Carrier keeps runner sockets and the runs it executes in its own process, so
only one process may serve at a time. Platforms that start the new process
before stopping the old one break that: Cloud Run counts an open websocket as
an in-flight request and keeps the old instance alive (up to the request
timeout) while the new one takes traffic. The runners stay connected to the
old instance, and runs that start on the new one wait for them in vain.

Sequence (``INSTANCE_TAKEOVER_*`` settings):

1. **Claim.** ``claim_delay_s`` after startup it takes the next generation
   (an atomic ``$inc``). Generations only grow, so of two processes starting
   at once the later claim wins. While an older generation is still alive,
   it claims only once traffic is routed to it (``serving_check``; in the
   app: the :class:`TrafficSignal` that the ``TrafficSeenMiddleware`` sets on
   the first real request, i.e. not a health/readiness probe and not a
   loopback self-call). A process that gets no traffic (a revision deployed
   without traffic, a new revision before traffic moves to it, a rolled-back
   one) never displaces the one that serves; if the platform then started a
   fresh instance of the serving version, that one would claim back, and the
   two would kill each other in turn. It waits for traffic indefinitely,
   cheaply. Nothing here is platform-specific: the evidence is a request.
2. **Hand-over wait.** Before it runs startup recovery and its schedulers, it
   waits until every older live generation has acknowledged the hand-over,
   looks dead (no heartbeat for ``2 * heartbeat_s + poll_s``), or
   ``handover_timeout_s`` passed. So a run is never resumed here while the
   old process still executes it.
3. **Active.** ``on_active`` starts what the restart path starts: the
   schedulers and startup recovery. Every ``poll_s`` it reads the document;
   every ``heartbeat_s`` it refreshes its live entry.
4. **Yield.** A process that sees a newer generation runs ``on_yield`` (stop
   schedulers, close runner sockets with 4000 so the runners reconnect to
   the new process), acknowledges by dropping its live entry, and exits. The
   runs it was executing are left exactly as a crash leaves them, and the new
   process's restart recovery resumes them (runner steps re-attach by their
   stored connection id). A process never claims again after yielding.

The newest process that gets traffic wins, also when that
is an older revision (a rollback). This assumes the platform does not
restart a process that exited on its own: true for Cloud Run (an instance of
a revision without traffic is not replaced), not for a Kubernetes container
(restartPolicy: Always), which is why the setting is on by default only on
Cloud Run.

**Churn breaker.** If the generation advanced more than ``churn_max_claims``
times within ``churn_window_s`` anyway, instances are displacing each other
and abandoning their in-process runs each time. A process that sees this
logs an ERROR and from then on neither claims (unless no older generation is
alive) nor yields; an operator has to look.
"""

from __future__ import annotations

import asyncio
import logging
import os
import socket
import sys
import uuid
from datetime import datetime, timedelta, timezone
from typing import Awaitable, Callable, Literal

from app.domain.models.instance_generation import GenerationState, InstanceIdentity
from app.infrastructure.persistence.instance_generation_backend import InstanceGenerationBackend

logger = logging.getLogger(__name__)

# starting: before the claim (also while waiting for traffic); passive: the
# churn breaker tripped, it will not claim unless the older generations die.
TakeoverState = Literal["starting", "passive", "waiting", "active", "yielded", "stopped"]


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


class TrafficSignal:
    """Whether a real request reached this process, i.e. traffic is routed here.

    Set by ``app.api.middleware.traffic_seen.TrafficSeenMiddleware``; the
    instance takeover claims only once it is set (while an older instance is
    alive). Probes and loopback self-calls do not set it.
    """

    def __init__(self) -> None:
        self.seen = False
        self.first: str | None = None

    def mark(self, what: str) -> None:
        if not self.seen:
            self.seen = True
            self.first = what
            logger.info("instance takeover: first request routed to this instance: %s", what)

    async def __call__(self) -> bool:
        return self.seen


_traffic_signal = TrafficSignal()


def get_traffic_signal() -> TrafficSignal:
    return _traffic_signal


def make_identity(revision: str | None = None) -> InstanceIdentity:
    """This process: a random id, the Cloud Run revision when there is one, the host name."""
    return InstanceIdentity(
        instance_id=uuid.uuid4().hex[:12],
        revision=revision or "",
        host=socket.gethostname(),
        started_at=_utcnow(),
    )


def exit_process() -> None:
    """Leave now, without running anything else on the event loop.

    ``os._exit`` on purpose: a graceful shutdown would keep the in-process
    runs going while the new process already resumes them.
    """
    logger.warning("instance takeover: exiting so the platform reaps this instance")
    try:
        import sentry_sdk

        sentry_sdk.flush(timeout=2)
    except Exception:  # noqa: BLE001 - best effort on the way out
        pass
    for handler in logging.getLogger().handlers:
        try:
            handler.flush()
        except Exception:  # noqa: BLE001
            pass
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(0)


class InstanceTakeover:
    def __init__(
        self,
        backend: InstanceGenerationBackend,
        identity: InstanceIdentity,
        *,
        on_active: Callable[[], Awaitable[None]],
        on_yield: Callable[[], Awaitable[None]],
        poll_s: float = 5.0,
        heartbeat_s: float = 15.0,
        claim_delay_s: float = 10.0,
        handover_timeout_s: float = 60.0,
        serving_check: Callable[[], Awaitable[bool]] | None = None,
        churn_max_claims: int = 4,
        churn_window_s: float = 900.0,
        exit: Callable[[], None] = exit_process,
        clock: Callable[[], datetime] = _utcnow,
        sleep: Callable[[float], Awaitable[None]] = asyncio.sleep,
    ) -> None:
        self.backend = backend
        self.identity = identity
        self._on_active = on_active
        self._on_yield = on_yield
        self.poll_s = max(0.5, float(poll_s))
        self.heartbeat_s = max(self.poll_s, float(heartbeat_s))
        self.claim_delay_s = max(0.0, float(claim_delay_s))
        self.handover_timeout_s = max(0.0, float(handover_timeout_s))
        self._serving_check = serving_check
        self.churn_max_claims = max(0, int(churn_max_claims))
        self.churn_window = timedelta(seconds=max(0.0, float(churn_window_s)))
        self.churn_tripped = False
        self._exit = exit
        self._clock = clock
        self._sleep = sleep
        self.generation: int | None = None
        self.state: TakeoverState = "starting"

    @property
    def stale_after(self) -> timedelta:
        """A live generation without a heartbeat for this long is taken as dead."""
        return timedelta(seconds=2 * self.heartbeat_s + self.poll_s)

    async def run(self) -> None:
        """The whole lifecycle; returns once yielded (after ``exit``) or cancelled."""
        await self._sleep(self.claim_delay_s)
        await self._await_claim_allowed()
        await self._claim()
        if not await self._await_handover():
            return
        self.state = "active"
        try:
            await self._on_active()
        except Exception:
            logger.exception("instance takeover: starting the active instance's background work failed")
        await self._watch()

    async def stop(self) -> None:
        """Graceful shutdown: let a successor start without waiting for our heartbeat to go stale."""
        if self.generation is not None and self.state in ("waiting", "active"):
            self.state = "stopped"
            try:
                await self.backend.release([self.generation])
            except Exception:
                logger.warning("instance takeover: releasing generation %s on shutdown failed", self.generation, exc_info=True)

    # ── phases ──────────────────────────────────────────────────────────────

    async def _read(self) -> GenerationState | None:
        try:
            return await self.backend.read()
        except Exception:
            logger.warning("instance takeover: reading the generation document failed", exc_info=True)
            return None

    def _alive(self, state: GenerationState, below: int | None = None) -> list:
        """Live generations (below *below*, if given) with a recent heartbeat."""
        now = self._clock()
        return [
            g for g in state.live
            if (below is None or g.generation < below) and now - g.heartbeat_at < self.stale_after
        ]

    def _churning(self, state: GenerationState, limit: int) -> bool:
        """Whether more than *limit* claims happened within the churn window (trips the breaker)."""
        if self.churn_tripped:
            return True
        if not self.churn_max_claims:
            return False
        now = self._clock()
        recent = [t for t in state.claims if now - t <= self.churn_window]
        if len(recent) <= limit:
            return False
        self.churn_tripped = True
        logger.error(
            "instance takeover: the generation advanced %d times within %d min (now %d): instances are "
            "displacing each other. Churn breaker tripped: this process (instance %s, revision %s) "
            "no longer claims or yields; check the service's traffic split and instances",
            len(recent), int(self.churn_window.total_seconds() // 60), state.generation,
            self.identity.instance_id, self.identity.revision or "-",
        )
        return True

    async def _await_claim_allowed(self) -> None:
        """Return once this process may claim (see the module docstring)."""
        last_reason = ""
        while True:
            state = await self._read()
            if state is not None and not self._alive(state):
                return  # nobody serves: claiming displaces no one
            # Our claim would be one more: it must keep the count at the limit.
            if state is not None and self._churning(state, self.churn_max_claims - 1):
                self.state = "passive"
            elif self._serving_check is None:
                return
            else:
                try:
                    if await self._serving_check():
                        return
                    reason = "no request has reached this instance yet (traffic not routed here)"
                except Exception as exc:  # noqa: BLE001 - never claim on an unknown answer
                    reason = f"the traffic check failed ({type(exc).__name__}: {exc})"
                if reason != last_reason:
                    logger.info("instance takeover: not claiming yet, %s; the old instance keeps serving", reason)
                    last_reason = reason
            await self._sleep(self.poll_s)

    async def _claim(self) -> None:
        while True:
            try:
                result = await self.backend.claim(self.identity, self._clock())
                break
            except Exception:
                logger.warning("instance takeover: claiming a generation failed; retrying", exc_info=True)
            await self._sleep(self.poll_s)
        self.generation = result.generation
        self.state = "waiting"
        prev = result.previous.holder
        logger.info(
            "instance takeover: claimed generation %d (instance %s, revision %s, host %s); previous holder: %s",
            self.generation, self.identity.instance_id, self.identity.revision or "-", self.identity.host,
            f"generation {result.previous.generation}, instance {prev.instance_id}, revision {prev.revision or '-'}"
            if prev else "none",
        )

    async def _await_handover(self) -> bool:
        """Wait for older generations to hand over; False when we were superseded meanwhile."""
        assert self.generation is not None
        deadline = self._clock() + timedelta(seconds=self.handover_timeout_s)
        while True:
            state = await self._read()
            if state is not None:
                if self._superseded(state):
                    await self._yield(state)
                    return False
                now = self._clock()
                older = [g for g in state.live if g.generation < self.generation]
                alive = self._alive(state, below=self.generation)
                if not alive or now >= deadline:
                    if alive:
                        logger.warning(
                            "instance takeover: generation(s) %s did not hand over within %ss; taking over anyway",
                            [g.generation for g in alive], int(self.handover_timeout_s),
                        )
                    elif older:
                        logger.info(
                            "instance takeover: generation(s) %s handed over or are gone",
                            [g.generation for g in older],
                        )
                    if older:
                        try:
                            await self.backend.release([g.generation for g in older])
                        except Exception:
                            logger.warning("instance takeover: pruning old generations failed", exc_info=True)
                    return True
            elif self._clock() >= deadline:
                return True
            await self._sleep(self.poll_s)

    async def _watch(self) -> None:
        assert self.generation is not None
        last_heartbeat = self._clock()
        while self.state == "active":
            await self._sleep(self.poll_s)
            if self.state != "active":
                return
            state = await self._read()
            if state is not None and self._superseded(state):
                await self._yield(state)
                return
            now = self._clock()
            if (now - last_heartbeat).total_seconds() >= self.heartbeat_s:
                try:
                    await self.backend.heartbeat(self.generation, self.identity, now)
                    last_heartbeat = now
                except Exception:
                    logger.warning("instance takeover: heartbeat failed", exc_info=True)

    def _superseded(self, state: GenerationState) -> bool:
        """A newer generation exists and the churn breaker allows yielding to it."""
        assert self.generation is not None
        if state.generation <= self.generation:
            return False
        return not self._churning(state, self.churn_max_claims)

    async def _yield(self, state: GenerationState) -> None:
        assert self.generation is not None
        was = self.state
        self.state = "yielded"
        holder = state.holder
        logger.warning(
            "instance takeover: generation %d (revision %s) superseded by generation %d "
            "(revision %s, instance %s); handing over%s",
            self.generation, self.identity.revision or "-", state.generation,
            holder.revision if holder and holder.revision else "-", holder.instance_id if holder else "?",
            "" if was == "active" else " (was not active yet)",
        )
        try:
            await self._on_yield()
        except Exception:
            logger.exception("instance takeover: handing over failed; exiting anyway")
        try:
            await self.backend.release([self.generation])
        except Exception:
            logger.warning("instance takeover: acknowledging the hand-over failed", exc_info=True)
        self._exit()
