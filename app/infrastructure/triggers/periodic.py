"""A periodic job that runs on one replica at a time.

The seam between the ``gbrain_events`` poller and *how* "one replica at a
time" is achieved. Today: :class:`LeasedPeriodicTick`, which takes a named
lease (``acquire_lease`` of the runner backend: a Mongo document with a holder
and an expiry) before every tick, so of several replicas only the holder
polls, and another takes over within one lease period when it dies.

TODO(run-ownership/cron, CONTRACT.md section 4): replace LeasedPeriodicTick
with a PeriodicTick backed by the claimed-schedule mechanism (the Mongo
``schedules`` collection, ``next_fire_at`` claimed with findOneAndUpdate) once
that lands. Only the wiring in ApplicationContainer.startup changes; the
poller depends on nothing but :class:`PeriodicTick`.
"""
from __future__ import annotations

import asyncio
import logging
import os
import socket
import uuid
from datetime import datetime, timedelta, timezone
from typing import Any, Awaitable, Callable, Protocol

logger = logging.getLogger(__name__)

TickFn = Callable[[], Awaitable[None]]


class PeriodicTick(Protocol):
    """Calls a coroutine function every so often, on at most one replica."""

    def start(self, fn: TickFn) -> None: ...

    def poke(self) -> None:
        """Tick soon (e.g. a wake push arrived), without waiting a full interval."""

    async def stop(self) -> None: ...


def _holder_id() -> str:
    return f"{socket.gethostname()}:{os.getpid()}:{uuid.uuid4().hex[:8]}"


class LeasedPeriodicTick:
    """A :class:`PeriodicTick` guarded by a named lease.

    *lease_backend* has ``acquire_lease(name, holder, now, until) -> bool``
    (``app.infrastructure.persistence.runner_backend``). ``None``: no lease,
    every tick runs (one process, tests).
    """

    def __init__(
        self,
        name: str,
        lease_backend: Any,
        *,
        interval_s: float,
        lease_s: float,
        holder: str | None = None,
        when: Callable[[], bool] | None = None,
    ) -> None:
        self.name = name
        # Cheap local check before the lease round trip: nothing to do, no tick.
        self._when = when
        self._backend = lease_backend
        self._interval = max(0.05, float(interval_s))
        self._lease = max(self._interval * 2, float(lease_s))
        self.holder = holder or _holder_id()
        self._task: asyncio.Task | None = None
        self._wake = asyncio.Event()

    def start(self, fn: TickFn) -> None:
        if self._task is not None and not self._task.done():
            return
        self._task = asyncio.create_task(self._loop(fn), name=f"periodic-{self.name}")

    def poke(self) -> None:
        self._wake.set()

    async def stop(self) -> None:
        task, self._task = self._task, None
        if task is None:
            return
        task.cancel()
        try:
            await task
        except (asyncio.CancelledError, Exception):  # noqa: BLE001 - shutting down
            pass

    async def holds_lease(self) -> bool:
        if self._backend is None:
            return True
        now = datetime.now(timezone.utc)
        try:
            return bool(await self._backend.acquire_lease(
                self.name, self.holder, now, now + timedelta(seconds=self._lease),
            ))
        except Exception:  # noqa: BLE001 - a lease store hiccup skips one tick
            logger.warning("periodic %s: taking the lease failed", self.name, exc_info=True)
            return False

    async def run_once(self, fn: TickFn) -> bool:
        """One tick: run *fn* if this replica holds the lease. Whether it ran."""
        if self._when is not None and not self._when():
            return False
        if not await self.holds_lease():
            return False
        try:
            await fn()
        except Exception:  # noqa: BLE001 - one failed tick must not end the loop
            logger.exception("periodic %s: tick failed", self.name)
        return True

    async def _loop(self, fn: TickFn) -> None:
        while True:
            try:
                await asyncio.wait_for(self._wake.wait(), timeout=self._interval)
            except asyncio.TimeoutError:
                pass
            self._wake.clear()
            await self.run_once(fn)
