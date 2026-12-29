"""A dynamic step's side of the runtime quota queue (app.application.quota_queue).

The job DAG (``engine.JobDag``) decides synchronously; this reads the locks it
needs before a pass and carries out what the pass did with runtimes after it:
lock a runtime a job hit the limit of, queue the run behind a locked one,
release one a job is done with. When every job left waits for quota and
nothing runs, :meth:`DynamicQuota.park` parks the run (``QuotaParked``): the
job graph stops instead of sleeping, and resumes from the mirrored DAG when
the queue lets it use a runtime again.
"""
from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass, field
from datetime import datetime
from typing import TYPE_CHECKING, NoReturn

from app.infrastructure.orchestration.usage_limits import QuotaParked, clock

if TYPE_CHECKING:  # pragma: no cover
    from app.application.quota_queue import QuotaQueue
    from app.infrastructure.orchestration.dynamic.engine import JobDag


@dataclass
class DynamicQuota:
    queue: "QuotaQueue"
    run_id: str
    step_id: str
    fail_on_quota: bool
    # When the run first waited for quota (from its pause): its place in queues.
    since: datetime | None = None
    # Job runtimes this run is locked on, queued for or active on.
    touched: set[str] = field(default_factory=set)

    async def blocked(self, keys: Iterable[str]) -> dict[str, datetime | None]:
        """The runtimes among *keys* this run may not use now (key → locked until, None: queue ahead)."""
        now = clock().now()
        out: dict[str, datetime | None] = {}
        for key in dict.fromkeys(keys):
            lock = await self.queue.store.get(key)
            if lock is None:
                continue
            if (lock.active is not None and lock.active.run_id == self.run_id) or any(
                    e.run_id == self.run_id for e in lock.queue):
                self.touched.add(key)  # from before a park: let go of it when done
            if self.fail_on_quota and not lock.limited(now):
                continue  # a run that does not wait only minds a runtime out of quota
            if lock.limited(now) and await self.queue.has_capacity(key):
                continue  # a pool with a member in quota: the step moves to that member
            if not lock.admits(self.run_id, now):
                out[key] = lock.locked_until if lock.limited(now) else None
        return out

    async def admitted(self, keys: Iterable[str]) -> list[str]:
        """The runtimes among *keys* this run may use now."""
        blocked = await self.blocked(keys)
        return [k for k in dict.fromkeys(keys) if k not in blocked]

    async def apply(self, dag: "JobDag") -> None:
        """Carry out what a pass of *dag* did with runtimes."""
        wait = not self.fail_on_quota
        if wait and (dag.quota_hits or dag.quota_waits) and self.since is None:
            self.since = clock().now()
        for key, limit in dag.quota_hits:
            await self.queue.store.lock(
                key, locked_until=limit.resume_at, kind=limit.kind, message=limit.message,
                resets_at=limit.resets_at, run_id=self.run_id if wait else None, step_id=self.step_id,
                since=self.since,
            )
            if not wait:
                await self.queue.store.clear_active(key, self.run_id)
        if wait:
            for key in dag.quota_waits:
                await self.queue.store.enqueue(key, self.run_id, self.step_id, self.since)
        hit = {k for k, _ in dag.quota_hits}
        done = {k for k, _ in dag.quota_done}
        answered = {k for k, ok in dag.quota_done if ok}
        self.touched |= hit | set(dag.quota_waits) | done
        for key in done - hit:
            # Confirms the quota is back only if one of its jobs finished on it.
            await self.queue.done(run_id=self.run_id, key=key, answered=key in answered)
        dag.quota_hits, dag.quota_waits, dag.quota_done = [], [], []
        # Runtimes no job of this run needs any more (moved, cancelled,
        # finished on another): stop holding them or waiting for them.
        in_use = {
            dag.quota_key(j.agent_id) for j in dag.state.jobs if j.status in ("pending", "running", "waiting")
        }
        await self._let_go(self.touched - in_use - hit)

    async def finish(self) -> None:
        """The dynamic step is over: let go of every runtime it held or waited for."""
        await self._let_go(set(self.touched))

    async def _let_go(self, keys: set[str]) -> None:
        for key in keys:
            self.touched.discard(key)
            lock = await self.queue.store.get(key)
            if lock is None:
                continue
            if any(e.run_id == self.run_id for e in lock.queue):
                await self.queue.store.remove(key, self.run_id)
            if lock.active is not None and lock.active.run_id == self.run_id:
                # Not needed any more: it gives up the probe without an answer.
                await self.queue.done(run_id=self.run_id, key=key, answered=False)
            else:
                await self.queue.store.delete_if_idle(key, clock().now())

    async def park(self, keys: list[str]) -> NoReturn:
        """Every job left waits for quota: park the run in the first runtime's queue."""
        key = keys[0]
        self.touched |= set(keys)
        lock = await self.queue.store.get(key)
        # Queued for each runtime it waits for; whichever lets it go first resumes it.
        self.since = self.since or clock().now()
        for k in keys:
            await self.queue.store.enqueue(k, self.run_id, self.step_id, self.since)
        message = (lock.message or lock.kind) if lock is not None else "waiting for quota"
        raise QuotaParked(key, self.step_id, message)
