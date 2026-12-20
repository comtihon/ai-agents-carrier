"""What a run does when an agent's or the meta-LLM's runtime is out of quota.

Every workflow chooses with ``fail_on_quota`` (default ``true``):

* ``true``: the run fails as soon as a step's runtime hits its usage limit or
  runs out of credits, and as soon as it reaches a step whose runtime is
  already out of quota.
* ``false``: the runtime is locked (until its reset, else for
  ``QUOTA_RETRY_SECONDS``) and the run is **parked**: it raises
  ``QuotaParked`` out of the step, the graph stream sets it ``waiting_quota``
  and lets go of it. No task or process waits for it; it is an entry on the
  runtime's lock in MongoDB and a LangGraph checkpoint. Runs that later reach
  a step on the same runtime wait on the lock too, in the order they first
  waited.

The lock only knows who waits; it does not ration the runtime. When the quota
is back, :meth:`QuotaQueue.tick` releases every waiting run at once, in that
order, and the runtime's concurrency limit (app.application.concurrency)
decides how many run at a time: released runs join its FIFO queue by when they
first waited (``queue_since``). "Back" is the reported reset time having
passed, or :meth:`QuotaQueue.resume_now` (credits added). Without a reset time
the run that waited longest goes alone first, as a probe; once its step got
through, the rest follow. A released run still out of quota parks again at
its old place and renews the lock.

Locks are per runtime (``app.infrastructure.orchestration.usage_limits.quota_key``):
agents sharing a runner's agent or a pool share one quota and one queue.
"""
from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable
from datetime import datetime
from typing import NoReturn

from app.domain.models.quota_lock import QuotaLock
from app.infrastructure.orchestration.usage_limits import QuotaParked, UsageLimit
from app.infrastructure.persistence.quota_lock_backend import InMemoryQuotaLockStore, QuotaLockStore

logger = logging.getLogger(__name__)

# Statuses of a run that will never come back for its queue place.
_FINAL = ("completed", "failed", "cancelled", "rejected")
# A status that could not be read.
_UNKNOWN = "unknown"

Resume = Callable[[str], Awaitable[bool]]
RunStatus = Callable[[str], Awaitable[str | None]]


class QuotaExceededError(RuntimeError):
    """The step's runtime is out of quota and the workflow has ``fail_on_quota`` on."""


def _now() -> datetime:
    from app.infrastructure.orchestration.usage_limits import clock

    return clock().now()


def _until(lock: QuotaLock | None) -> str:
    if lock is None or lock.locked_until is None:
        return "its queue is drained"
    return lock.locked_until.isoformat()


class QuotaQueue:
    def __init__(
        self,
        store: QuotaLockStore | None = None,
        *,
        resume: Resume | None = None,
        run_status: RunStatus | None = None,
    ) -> None:
        self.store = store or InMemoryQuotaLockStore()
        # Resumes a parked run (waiting_quota → running, executed in the
        # background); False when the run was not waiting any more.
        self._resume = resume
        # The run's current status (None: gone).
        self._run_status = run_status

    def bind(self, *, resume: Resume | None = None, run_status: RunStatus | None = None) -> None:
        if resume is not None:
            self._resume = resume
        if run_status is not None:
            self._run_status = run_status

    # ─── called by steps ─────────────────────────────────────────────────────

    async def admit(
        self, *, run_id: str | None, key: str, step_id: str, fail_on_quota: bool, since: datetime | None = None,
    ) -> None:
        """Before a step uses the runtime *key*: return to go ahead, else fail or park.

        *since*: when the run first waited for quota (it keeps its place in the queue).
        Raises ``QuotaExceededError`` (fail_on_quota) or ``QuotaParked``.
        """
        lock = await self.store.get(key)
        now = _now()
        if lock is None or lock.admits(run_id or "", now):
            return
        reason = lock.message or lock.kind
        if fail_on_quota or run_id is None:
            if not lock.limited(now):
                # The quota is back and runs queued for it are being resumed:
                # a run that does not wait has no place in that queue.
                return
            raise QuotaExceededError(
                f"[step '{step_id}'] runtime '{key}' is out of quota ({reason}) until {_until(lock)}; "
                "the workflow has fail_on_quota on, so the run fails instead of waiting"
            )
        await self.store.enqueue(key, run_id, step_id, since)
        logger.info("run %s: step '%s' queued behind runtime '%s' (%s)", run_id, step_id, key, reason)
        raise QuotaParked(key, step_id, reason)

    async def hit(
        self, *, run_id: str | None, key: str, step_id: str, limit: UsageLimit, fail_on_quota: bool,
        since: datetime | None = None,
    ) -> NoReturn:
        """The step's runtime *key* answered with a usage limit: lock it, then fail or park the run.

        *since*: when the run first waited for quota, so a run that hits the
        limit again goes back to its place in the queue, not to the end.
        """
        wait = not fail_on_quota and run_id is not None
        await self.store.lock(
            key, locked_until=limit.resume_at, kind=limit.kind, message=limit.message, resets_at=limit.resets_at,
            run_id=run_id if wait else None, step_id=step_id, since=since,
        )
        if not wait:
            # Not queued: a run that held the runtime gives it up for the next one.
            if run_id is not None:
                await self.store.clear_active(key, run_id)
            raise QuotaExceededError(
                f"[step '{step_id}'] runtime '{key}' is out of quota ({limit.message or limit.kind}); "
                "the workflow has fail_on_quota on, so the run fails instead of waiting"
            )
        logger.info(
            "run %s: step '%s' parked, runtime '%s' out of quota until %s (%s)",
            run_id, step_id, key, limit.resume_at.isoformat(), limit.message,
        )
        raise QuotaParked(key, step_id, limit.message or limit.kind)

    async def done(self, *, run_id: str | None, key: str, answered: bool = True) -> None:
        """The run's step on *key* is over (answered, or failed for another reason).

        If it was the probe, the runtime answered: the whole queue may go.
        """
        if run_id is None:
            return
        lock = await self.store.get(key)
        if lock is None:
            return
        await self.store.release(key, run_id, answered=answered)
        if lock.active is not None and lock.active.run_id == run_id:
            await self.advance(key)

    # ─── the queue ───────────────────────────────────────────────────────────

    async def resume_now(self, key: str) -> bool:
        """The runtime has quota again (credits added): resume its whole queue now. False: no such lock."""
        if not await self.store.unlock(key, _now()):
            return False
        logger.info("runtime '%s': lock lifted by hand, resuming its queue", key)
        await self.advance(key)
        return True

    async def tick(self) -> None:
        """Resume the head of every due queue; forget runs that stopped waiting."""
        for lock in await self.store.list():
            try:
                await self.advance(lock.key)
            except Exception:
                logger.exception("quota queue: advancing runtime '%s' failed", lock.key)

    async def advance(self, key: str) -> None:
        lock = await self.store.get(key)
        if lock is None:
            return
        now = _now()
        if lock.active is not None:
            status = await self._status(lock.active.run_id)
            if status in ("running", _UNKNOWN):
                return  # its step is in progress (or we cannot tell): leave it
            # It stopped (failed, terminated) or parked again without saying so.
            await self.store.clear_active(key, lock.active.run_id)
            if status == "waiting_quota":
                await self.store.requeue_front(
                    key, lock.active.run_id, lock.active.step_id, lock.active.enqueued_at,
                )
        for entry in list(lock.queue):
            if await self._status(entry.run_id) in (*_FINAL, None):  # unknown stays
                await self.store.remove(key, entry.run_id)
        current = await self.store.get(key)
        if current is not None and current.releases_all(now):
            await self._release_all(key, now)
        else:
            await self._probe(key, now)
        await self.store.delete_if_idle(key, now)

    async def _release_all(self, key: str, now: datetime) -> None:
        """The quota is back: resume everyone queued, first come first served.

        They all start; the runtime's concurrency limit decides how many run at
        once (its own FIFO queue). One that hits the limit again parks again
        at its old place.
        """
        if self._resume is None:
            return
        entries = await self.store.claim_all(key, now)
        resumed = 0
        for entry in entries:
            status = await self._status(entry.run_id)
            if status in (*_FINAL, None):
                continue  # it stopped waiting
            if status == "running":
                # A dynamic step whose other jobs go on: with the lock gone the
                # runtime is free for it (it re-queues itself if it parks). A
                # static run is never "running" here: it hit a lock that is not
                # due yet, so this queue was not released.
                continue
            ok = False
            if status == "waiting_quota":
                try:
                    ok = await self._resume(entry.run_id)
                except Exception:
                    logger.exception("runtime '%s': resuming run %s failed", key, entry.run_id)
            if ok:
                resumed += 1
            else:
                # Not resumed (failed, or its status could not be read): keep
                # its place for the next tick.
                await self.store.enqueue(key, entry.run_id, entry.step_id, entry.enqueued_at)
        if entries:
            logger.info("runtime '%s': quota back, released %d queued run(s) (%d resumed)", key, len(entries), resumed)

    async def _probe(self, key: str, now: datetime) -> None:
        """Not known whether the quota is back: let the head of the queue through to find out."""
        while True:
            entry = await self.store.claim_next(key, now)
            if entry is None:
                break
            status = await self._status(entry.run_id)
            if status == "running":
                # It runs without being parked: a dynamic step whose other jobs
                # go on (it sees the claim and starts its jobs on this runtime),
                # or a run on its way to parking (the next tick finds it
                # waiting_quota, puts it back at the head and resumes it).
                logger.info("runtime '%s': run %s is running, it may use the runtime now", key, entry.run_id)
                break
            if status in (*_FINAL, None):
                await self.store.clear_active(key, entry.run_id)
                continue
            ok = False
            if status == "waiting_quota" and self._resume is not None:
                try:
                    ok = await self._resume(entry.run_id)
                except Exception:
                    logger.exception("runtime '%s': resuming run %s failed", key, entry.run_id)
            if ok:
                logger.info("runtime '%s': resumed run %s at step '%s'", key, entry.run_id, entry.step_id)
            else:
                # Not resumed (no resumer, failed, or status unknown): back at
                # the head, tried again on the next tick.
                await self.store.requeue_front(key, entry.run_id, entry.step_id, entry.enqueued_at)
            break

    async def _status(self, run_id: str) -> str | None:
        if self._run_status is None:
            return "waiting_quota"
        try:
            return await self._run_status(run_id)
        except Exception:
            logger.warning("quota queue: reading run %s failed", run_id, exc_info=True)
            return _UNKNOWN  # keep its place, look again on the next tick


_queue: QuotaQueue | None = None


def get_quota_queue() -> QuotaQueue:
    """The process's queue (the container sets the Mongo-backed one at startup)."""
    global _queue
    if _queue is None:
        _queue = QuotaQueue()
    return _queue


def set_quota_queue(queue: QuotaQueue | None) -> None:
    global _queue
    _queue = queue
