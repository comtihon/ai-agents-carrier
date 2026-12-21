"""Distributed run ownership: which carrier replica executes which run.

Every replica may start, resume and take over runs. Exactly one executes a
given run at a time, enforced in MongoDB:

* **Lease.** Executing a run (``stream_graph_to_pause``) happens inside
  ``RunOwnershipService.hold(run)``. Entering claims the run: ``owner_id`` is
  set to this process, ``epoch`` goes up, ``lease_expires_at`` is set. A
  heartbeat pushes the lease forward while the run executes; leaving the hold
  (the run paused, finished or failed) clears the owner.
* **Fencing.** Every run write is conditional on the ``epoch`` the writer
  loaded (``MongoGraphRunRepository.update``). The epoch goes up on every
  change of hands, so a replica that lost the run cannot overwrite its new
  owner: its write raises ``StaleRunWriteError``.
* **Lost lease.** When a heartbeat finds the run is no longer this process's
  (taken over after the lease ran out, or terminated), the executing task is
  cancelled and the hold raises ``RunOwnershipLostError``; the run stops here.
* **Takeover.** ``TakeoverSweeper`` runs on every replica. It claims running
  runs whose lease ran out (their replica died) one at a time, bumping the
  epoch and the crash-loop counter, and resumes them. A run that keeps
  killing whoever resumes it is quarantined after
  ``RUN_RECOVERY_MAX_ATTEMPTS``, as startup recovery did.
* **Terminate.** ``force_claim`` takes the run whatever its lease, which
  fences out the executing replica; that replica's next heartbeat (or write)
  fails and its task stops.

A paused run (``waiting_approval``, ``waiting_agent``) has no owner. Whichever
replica receives the approval or the agent callback claims it to resume.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import os
import random
import socket
import uuid
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, AsyncIterator, Awaitable, Callable

from app.domain.exceptions import RunBusyError, RunOwnershipLostError

if TYPE_CHECKING:
    from app.domain.models.graph_run import GraphRun
    from app.infrastructure.persistence.mongo import (
        MongoGraphRunRepository,
        OwnershipToken,
        RecoveryCandidate,
    )

logger = logging.getLogger(__name__)

INCOMPLETE_STATUSES = ("running", "waiting_approval", "waiting_agent", "waiting_quota")


def make_owner_id() -> str:
    """A name for this process, unique across restarts: host, pid and a nonce."""
    return f"{socket.gethostname()}:{os.getpid()}:{uuid.uuid4().hex[:8]}"


@dataclass
class _Hold:
    run_id: str
    epoch: int
    task: asyncio.Task | None
    run: "GraphRun"
    renewed_at: float
    depth: int = 1
    lost: bool = False
    reason: str = ""


class RunOwnershipService:
    """This process's leases on the runs it executes."""

    def __init__(
        self,
        repository: "MongoGraphRunRepository",
        *,
        owner_id: str | None = None,
        lease_ttl_s: float = 60.0,
        heartbeat_s: float = 15.0,
        acquire_wait_s: float = 15.0,
        acquire_poll_s: float = 0.5,
    ) -> None:
        self._repo = repository
        self.owner_id = owner_id or make_owner_id()
        self.lease_ttl_s = lease_ttl_s
        self.heartbeat_s = heartbeat_s
        self.acquire_wait_s = acquire_wait_s
        self.acquire_poll_s = acquire_poll_s
        self._holds: dict[str, _Hold] = {}
        self._heartbeat_task: asyncio.Task | None = None

    # ── lifecycle ────────────────────────────────────────────────────────────

    def start(self) -> None:
        if self._heartbeat_task is None or self._heartbeat_task.done():
            self._heartbeat_task = asyncio.create_task(self._heartbeat_loop(), name="run-ownership-heartbeat")

    async def stop(self) -> None:
        """Stop heartbeating and hand every run this process executes to its peers."""
        if self._heartbeat_task is not None:
            self._heartbeat_task.cancel()
            with contextlib.suppress(asyncio.CancelledError, Exception):
                await self._heartbeat_task
            self._heartbeat_task = None
        await self.abandon_all("this replica is shutting down")

    # ── queries ──────────────────────────────────────────────────────────────

    def owns(self, run_id: str) -> bool:
        held = self._holds.get(run_id)
        return held is not None and not held.lost

    def held_run_ids(self) -> list[str]:
        return [rid for rid, h in self._holds.items() if not h.lost]

    # ── holding a run ────────────────────────────────────────────────────────

    @contextlib.asynccontextmanager
    async def hold(self, run: "GraphRun") -> AsyncIterator[None]:
        """Own *run* while the block executes it.

        Raises ``RunBusyError`` (before the block runs) when another replica
        executes the run, it is no longer incomplete, or *run* is an outdated
        copy. Raises ``RunOwnershipLostError`` (out of the block) when the run
        was taken from this process while it executed; the block is cancelled.
        Re-entrant within one task.
        """
        task = asyncio.current_task()
        held = self._holds.get(run.id)
        if held is not None and not held.lost:
            if held.task is task:
                held.depth += 1
                run.owner_id, run.epoch = self.owner_id, held.epoch
                try:
                    yield
                finally:
                    held.depth -= 1
                return
            raise RunBusyError(run.id, "another task of this replica executes it")
        token = await self._acquire(run)
        run.owner_id = self.owner_id
        run.epoch = token.epoch
        run.lease_expires_at = token.lease_expires_at
        held = _Hold(run.id, token.epoch, task, run, asyncio.get_running_loop().time())
        self._holds[run.id] = held
        try:
            yield
        except asyncio.CancelledError:
            if held.lost and task is not None:
                task.uncancel()
                raise RunOwnershipLostError(run.id, held.reason) from None
            raise
        finally:
            if self._holds.get(run.id) is held:
                del self._holds[run.id]
            if not held.lost:
                try:
                    await asyncio.shield(self._repo.release_ownership(run.id, self.owner_id, held.epoch))
                except Exception:
                    logger.warning("run %s: releasing ownership failed; the lease runs out instead", run.id, exc_info=True)
                run.owner_id = None
                run.lease_expires_at = None

    async def _acquire(self, run: "GraphRun") -> "OwnershipToken":
        loop = asyncio.get_running_loop()
        deadline = loop.time() + self.acquire_wait_s
        while True:
            token = await self._repo.acquire_ownership(run.id, self.owner_id, run.epoch, self.lease_ttl_s)
            if token is not None:
                return token
            state = await self._repo.get_ownership(run.id)
            if state is None:
                raise RunBusyError(run.id, "it does not exist")
            if state.status not in INCOMPLETE_STATUSES:
                raise RunBusyError(run.id, f"it is {state.status}")
            if (state.epoch or 0) != (run.epoch or 0):
                raise RunBusyError(
                    run.id, f"it changed hands since it was loaded (epoch {run.epoch} → {state.epoch})",
                )
            # Same epoch, live lease of another replica: it is about to let go
            # (it pauses the run right now). Wait a little for that.
            if loop.time() >= deadline:
                raise RunBusyError(run.id, f"replica {state.owner_id} executes it")
            await asyncio.sleep(self.acquire_poll_s)

    async def force_claim(self, run_id: str, reason: str) -> "OwnershipToken | None":
        """Take *run_id* whatever its lease (terminate); fences out its executor.

        A local executor is cancelled right away; a remote one stops at its
        next heartbeat or write. None when the run is no longer incomplete.
        """
        token = await self._repo.acquire_ownership(run_id, self.owner_id, 0, self.lease_ttl_s, force=True)
        held = self._holds.get(run_id)
        if held is not None:
            self._lose(held, reason)
        return token

    async def release(self, run_id: str, epoch: int) -> None:
        """Let go of a run claimed with ``force_claim`` (or by the sweeper)."""
        if self.owns(run_id):
            return
        try:
            await self._repo.release_ownership(run_id, self.owner_id, epoch)
        except Exception:
            logger.warning("run %s: releasing ownership failed", run_id, exc_info=True)

    def cancel_local(self, run_id: str, reason: str) -> bool:
        """Stop this process's execution of *run_id*, if it has one."""
        held = self._holds.get(run_id)
        if held is None or held.lost:
            return False
        self._lose(held, reason)
        return True

    def _lose(self, held: _Hold, reason: str) -> None:
        held.lost = True
        held.reason = reason
        held.run.owner_id = None
        logger.warning("run %s: %s; stopping its execution on this replica", held.run_id, reason)
        if held.task is not None and not held.task.done():
            held.task.cancel()

    # ── heartbeat ────────────────────────────────────────────────────────────

    async def _heartbeat_loop(self) -> None:
        while True:
            await asyncio.sleep(self.heartbeat_s)
            try:
                await self.heartbeat_once()
            except Exception:
                logger.exception("run ownership heartbeat failed")

    async def heartbeat_once(self) -> None:
        """Renew every lease this process holds; stop the runs it lost."""
        loop = asyncio.get_running_loop()
        for held in list(self._holds.values()):
            if held.lost:
                continue
            try:
                ok = await self._repo.renew_ownership(held.run_id, self.owner_id, held.epoch, self.lease_ttl_s)
            except Exception:
                logger.warning("run %s: lease renewal failed", held.run_id, exc_info=True)
                # Unreachable Mongo for longer than the lease: a peer may own
                # the run by now, so stop rather than run it twice.
                if loop.time() - held.renewed_at > self.lease_ttl_s:
                    self._lose(held, "lease could not be renewed before it ran out")
                continue
            if ok:
                held.renewed_at = loop.time()
            else:
                self._lose(held, "lease lost (the run was taken over or terminated)")

    async def abandon_all(self, reason: str) -> list[str]:
        """Stop every local execution and end its lease now, so a peer takes over."""
        abandoned: list[str] = []
        for held in list(self._holds.values()):
            if held.lost:
                continue
            self._lose(held, reason)
            abandoned.append(held.run_id)
            try:
                await self._repo.release_ownership(held.run_id, self.owner_id, held.epoch, expire_only=True)
            except Exception:
                logger.warning("run %s: ending the lease on hand-over failed", held.run_id, exc_info=True)
        return abandoned


class TakeoverSweeper:
    """Claims runs whose replica died, one at a time, and resumes them.

    Runs on every replica; the claim is a compare-and-set, so a run is taken
    over by exactly one. Replaces "recover every incomplete run at startup":
    a restarted single replica finds its own previous runs here (their lease
    ran out, or they were handed over), and a surviving replica finds the runs
    of a peer that died.
    """

    def __init__(
        self,
        repository: "MongoGraphRunRepository",
        ownership: RunOwnershipService,
        *,
        recover: Callable[["GraphRun"], Awaitable[None]],
        quarantine: Callable[["RecoveryCandidate"], Awaitable[None]],
        close_job: Callable[["RecoveryCandidate", str], Awaitable[None]],
        interval_s: float = 15.0,
        unowned_grace_s: float = 60.0,
        max_attempts: int = 3,
        batch: int = 20,
    ) -> None:
        self._repo = repository
        self._ownership = ownership
        self._recover = recover
        self._quarantine = quarantine
        self._close_job = close_job
        self.interval_s = interval_s
        self.unowned_grace_s = unowned_grace_s
        self.max_attempts = max_attempts
        self.batch = batch

    async def run(self) -> None:
        while True:
            try:
                await self.sweep_once()
            except Exception:
                logger.exception("run takeover sweep failed")
            # Jitter, so replicas started together do not sweep in lock-step.
            await asyncio.sleep(self.interval_s * (0.8 + 0.4 * random.random()))

    async def sweep_once(self) -> list[str]:
        """One pass; returns the ids of the runs this replica took over."""
        taken: list[str] = []
        candidates = await self._repo.list_takeover_candidates(self.unowned_grace_s, self.batch)
        for candidate in candidates:
            if self._ownership.owns(candidate.id):
                continue
            try:
                if self.max_attempts > 0 and candidate.recovery_attempts >= self.max_attempts:
                    await self._quarantine(candidate)
                    continue
                run = await self._repo.claim_for_takeover(
                    candidate.id, self._ownership.owner_id, self._ownership.lease_ttl_s, self.unowned_grace_s,
                )
                if run is None:
                    continue  # a peer got there first, or the run moved on
                logger.warning(
                    "run %s (workflow '%s'): taking over (epoch %d, recovery attempt %d)",
                    run.id, run.graph_id, run.epoch, run.recovery_attempts,
                )
                # Whatever of the run still executes in this process lost it:
                # stop its in-flight dynamic job attempts here, so their late
                # results do not reach the resumed execution.
                from app.infrastructure.orchestration.dynamic.hub import close_hubs

                close_hubs(run.id)
                # The previous owner's job attempts are lost with it: close
                # them, the resumed dynamic step dispatches them again.
                for job in await self._repo.list_open_job_runs(parent_run_id=run.id):
                    await self._close_job(job, "Parent run taken over by another replica; the parent retries this job")
                taken.append(run.id)
                await self._recover(run)
                # A resumed run is claimed again by its execution's hold (this
                # process already owns it, so nobody can slip in between). A
                # run the recovery settled instead (failed, parked) is let go.
                if run.status != "running":
                    await self._ownership.release(run.id, run.epoch)
            except Exception:
                logger.exception("run %s: takeover failed", candidate.id)
        await self._close_orphan_jobs()
        return taken

    async def _close_orphan_jobs(self) -> None:
        """Job attempts whose parent run ended (or vanished) without closing them."""
        for job in await self._repo.list_open_job_runs():
            try:
                status = await self._repo.get_status(job.parent_run_id) if job.parent_run_id else None
                if status not in INCOMPLETE_STATUSES:
                    await self._close_job(job, "Parent run is no longer active")
            except Exception:
                logger.exception("job run %s: closing orphan failed", job.id)


# Process-wide instance for code that reaches run execution without the
# container (stream_graph_to_pause called from a runner the container did
# not build). The container sets and clears it.
_service: RunOwnershipService | None = None


def get_run_ownership() -> RunOwnershipService | None:
    return _service


def set_run_ownership(service: RunOwnershipService | None) -> None:
    global _service
    _service = service


def resolve_ownership(runner: Any = None) -> RunOwnershipService | None:
    """The service a runner was built with, else the process-wide one."""
    own = getattr(runner, "_run_ownership", None) if runner is not None else None
    return own if isinstance(own, RunOwnershipService) else _service
