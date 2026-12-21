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
from datetime import datetime, timedelta
from typing import NoReturn

from app.domain.models.quota_lock import QuotaLock, QuotaQueueEntry
from app.infrastructure.orchestration.usage_limits import QuotaParked, UsageLimit
from app.infrastructure.persistence.quota_lock_backend import InMemoryQuotaLockStore, QuotaLockStore

logger = logging.getLogger(__name__)

# Statuses of a run that will never come back for its queue place.
_FINAL = ("completed", "failed", "cancelled", "rejected")
# A status that could not be read.
_UNKNOWN = "unknown"
# A run whose resume keeps failing goes to the end of the queue after this
# many tries in a row, so it does not hold up everyone behind it.
MAX_RESUME_FAILURES = 5

Resume = Callable[[str], Awaitable[bool]]
RunStatus = Callable[[str], Awaitable[str | None]]
# Whether a pool runtime ("pool:<id>") has a member online and in quota now.
Capacity = Callable[[str], Awaitable[bool]]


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
        capacity: Capacity | None = None,
    ) -> None:
        self.store = store or InMemoryQuotaLockStore()
        self._capacity = capacity
        # (key, run_id) → resumes that failed in a row (this process).
        self._failures: dict[tuple[str, str], int] = {}
        # Resumes a parked run (waiting_quota → running, executed in the
        # background); False when the run was not waiting any more.
        self._resume = resume
        # The run's current status (None: gone).
        self._run_status = run_status

    def bind(
        self, *, resume: Resume | None = None, run_status: RunStatus | None = None, capacity: Capacity | None = None,
    ) -> None:
        if resume is not None:
            self._resume = resume
        if run_status is not None:
            self._run_status = run_status
        if capacity is not None:
            self._capacity = capacity

    async def has_capacity(self, key: str) -> bool:
        """A pool runtime's lock does not hold while one of its members is online and in quota.

        A pool's quota is its members' accounts: one member out of quota (and
        the lock that recorded it) must not stop runs another member can take.
        Runtimes that are not pools, and any error, answer False.
        """
        if self._capacity is None or not key.startswith("pool:"):
            return False
        try:
            return await self._capacity(key)
        except Exception:
            logger.debug("capacity of runtime '%s' could not be read", key, exc_info=True)
            return False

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
        if lock.limited(now) and await self.has_capacity(key):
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
                self._failures.pop((key, entry.run_id), None)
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
            if status == "running":
                # A dynamic step whose other jobs go on: with the lock gone the
                # runtime is free for it (it re-queues itself if it parks). A
                # static run is never "running" here: it hit a lock that is not
                # due yet, so this queue was not released.
                continue
            if status not in ("waiting_quota", _UNKNOWN):
                continue  # it stopped waiting (finished, or waits for something else now)
            if status == "waiting_quota" and await self._try_resume(key, entry):
                resumed += 1
            else:
                await self._retry_later(key, entry, failed=status == "waiting_quota")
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
            if status not in ("waiting_quota", _UNKNOWN):
                # It stopped waiting (finished, or waits for something else now).
                await self.store.clear_active(key, entry.run_id)
                self._failures.pop((key, entry.run_id), None)
                continue
            if status == "waiting_quota" and self._resume is not None and await self._try_resume(key, entry):
                logger.info("runtime '%s': resumed run %s at step '%s'", key, entry.run_id, entry.step_id)
            elif self._resume is None:
                await self.store.requeue_front(key, entry.run_id, entry.step_id, entry.enqueued_at)
            else:
                await self._retry_later(key, entry, failed=status == "waiting_quota")
            break

    async def _try_resume(self, key: str, entry: QuotaQueueEntry) -> bool:
        assert self._resume is not None
        try:
            ok = await self._resume(entry.run_id)
        except Exception:
            logger.exception("runtime '%s': resuming run %s failed", key, entry.run_id)
            ok = False
        if ok:
            self._failures.pop((key, entry.run_id), None)
        return ok

    async def _retry_later(self, key: str, entry: QuotaQueueEntry, *, failed: bool) -> None:
        """Not resumed: try again on the next tick, from its place. A resume that *failed*
        ``MAX_RESUME_FAILURES`` times in a row goes to the end of the queue instead (an
        unreadable status does not count: the store is down, not the run)."""
        since = entry.enqueued_at
        if failed:
            n = self._failures.get((key, entry.run_id), 0) + 1
            self._failures[(key, entry.run_id)] = n
            if n >= MAX_RESUME_FAILURES:
                logger.error(
                    "runtime '%s': run %s could not be resumed %d times; moving it to the end", key, entry.run_id, n,
                )
                self._failures.pop((key, entry.run_id), None)
                lock = await self.store.get(key)
                last = max((e.enqueued_at for e in lock.queue), default=entry.enqueued_at) if lock else entry.enqueued_at
                # Strictly after everyone queued (ms precision in Mongo, ties sort by run id).
                since = max(_now(), last + timedelta(milliseconds=1))
        await self.store.requeue_front(key, entry.run_id, entry.step_id, since)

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
