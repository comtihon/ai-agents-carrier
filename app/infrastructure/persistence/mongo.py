from __future__ import annotations

import logging
import re
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from typing import Any

logger = logging.getLogger(__name__)

from motor.motor_asyncio import AsyncIOMotorClient, AsyncIOMotorCollection
from pymongo import ReturnDocument
from pymongo.errors import DuplicateKeyError

from app.core.config import Settings
from app.domain.exceptions import StaleRunWriteError
from app.domain.models.graph_run import GraphRun, RunnerWorkspace
from app.infrastructure.net.secret_mask import mask_secrets


class DuplicateTriggerError(Exception):
    """A run for this workflow was already started by the same Pub/Sub message."""

    def __init__(self, graph_id: str, trigger_message_id: str) -> None:
        super().__init__(f"workflow '{graph_id}' already has a run for message {trigger_message_id}")
        self.graph_id = graph_id
        self.trigger_message_id = trigger_message_id


class DuplicatePrHeadError(Exception):
    """A run already exists for this workflow + repo + PR + head SHA (``dedupe: pr_head``)."""

    def __init__(self, graph_id: str, pr_head_dedup_key: str) -> None:
        super().__init__(f"workflow '{graph_id}' already has a run for {pr_head_dedup_key}")
        self.graph_id = graph_id
        self.pr_head_dedup_key = pr_head_dedup_key


# Fields the run list never draws. This is where the weight sits: step_inputs
# alone averages 471 KB per run against 611 KB for the whole document, so a
# 13-row page was shipping — and sorting — megabytes to render a list of
# statuses.
_LIST_PROJECTION = {
    "state": 0,
    "step_inputs": 0,
    "step_outputs": 0,
    "routing_log": 0,
    "trace_data": 0,
    "dynamic": 0,
}


INCOMPLETE_STATUSES = ("running", "waiting_approval", "waiting_agent", "waiting_quota")

# Changed only by the ownership operations below. A full-run write leaves
# them as they are in Mongo, so a heartbeat is never undone by a writer
# holding an older copy of the run.
OWNERSHIP_FIELDS = ("owner_id", "epoch", "lease_expires_at", "heartbeat_at")


def _epoch_filter(epoch: int) -> Any:
    """Match *epoch*; 0 also matches runs written before epochs existed."""
    return epoch if epoch else {"$in": [0, None]}


@dataclass(frozen=True)
class OwnershipToken:
    """Who holds a run and at which epoch, as an ownership operation left it."""

    run_id: str
    owner_id: str | None
    epoch: int
    lease_expires_at: datetime | None


@dataclass(frozen=True)
class OwnershipState:
    """The ownership fields and status of a run, read without the run itself."""

    run_id: str
    status: str
    owner_id: str | None
    epoch: int
    lease_expires_at: datetime | None


@dataclass(frozen=True)
class RecoveryCandidate:
    """The few fields of an incomplete run startup recovery decides on."""

    id: str
    graph_id: str
    status: str
    kind: str = "workflow"
    recovery_attempts: int = 0
    parent_run_id: str | None = None


def _candidate(d: dict[str, Any]) -> RecoveryCandidate:
    return RecoveryCandidate(
        id=d["_id"],
        graph_id=d.get("graph_id", ""),
        status=d.get("status", ""),
        kind=d.get("kind", "workflow"),
        recovery_attempts=int(d.get("recovery_attempts") or 0),
        parent_run_id=d.get("parent_run_id"),
    )


_CANDIDATE_PROJECTION = {
    "_id": 1, "graph_id": 1, "status": 1, "kind": 1, "recovery_attempts": 1, "parent_run_id": 1,
}


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


class MongoGraphRunRepository:
    def __init__(self, collection: AsyncIOMotorCollection) -> None:
        self._collection = collection

    async def ensure_indexes(self) -> None:
        """Index the key the run list sorts on.

        Unindexed, Mongo sorts the whole matching set in memory, and these
        documents are large: 90 runs made a 55 MB collection, past the 32 MB
        sort limit, so `GET /workflows/runs` answered 500
        (QueryExceededMemoryLimitNoDiskUseAllowed) rather than a page.
        """
        await self._collection.create_index([("created_at", -1)])
        await self._collection.create_index([("graph_id", 1), ("created_at", -1)])
        await self._collection.create_index([("status", 1), ("created_at", -1)])
        # One run per Pub/Sub message and workflow: Pub/Sub delivers at least
        # once, and a redelivery must not start the run again.
        await self._collection.create_index(
            [("graph_id", 1), ("trigger_message_id", 1)],
            name="uniq_graph_trigger_message",
            unique=True,
            partialFilterExpression={"trigger_message_id": {"$type": "string"}},
        )
        # One run per (workflow, repo, PR, head SHA) for rules with
        # ``dedupe: pr_head``: permanent dedup regardless of time window.
        await self._collection.create_index(
            [("graph_id", 1), ("pr_head_dedup_key", 1)],
            name="uniq_pr_head_dedup",
            unique=True,
            partialFilterExpression={"pr_head_dedup_key": {"$type": "string"}},
        )
        # The takeover sweeper looks for running runs whose lease ran out.
        await self._collection.create_index(
            [("status", 1), ("lease_expires_at", 1)], name="status_lease",
        )
        # Dynamic job attempts are closed with their parent.
        await self._collection.create_index(
            [("parent_run_id", 1)], name="parent_run",
            partialFilterExpression={"parent_run_id": {"$type": "string"}},
        )

    async def create(self, run: GraphRun) -> None:
        """Insert a new run.

        Raises ``DuplicateTriggerError`` when the run carries a
        ``trigger_message_id`` that already started a run of the same workflow.
        Raises ``DuplicatePrHeadError`` when the run carries a
        ``pr_head_dedup_key`` that already has a run of the same workflow.
        """
        run.touch()
        try:
            await self._collection.insert_one(self._to_doc(run))
        except DuplicateKeyError as exc:
            if run.trigger_message_id:
                raise DuplicateTriggerError(run.graph_id, run.trigger_message_id) from exc
            if run.pr_head_dedup_key:
                raise DuplicatePrHeadError(run.graph_id, run.pr_head_dedup_key) from exc
            raise

    async def update(self, run: GraphRun) -> None:
        """Write the whole run, fenced on the epoch it was loaded at.

        Raises ``StaleRunWriteError`` when the run changed hands since (taken
        over by another replica, or terminated): the caller holds an outdated
        copy and, if it was executing the run, must stop. The ownership fields
        are not written (see ``OWNERSHIP_FIELDS``). A run that is not stored
        yet is inserted, as the unconditional upsert used to.

        ``pr_head_dedup_key`` is intentionally kept on terminal states so the
        one-run-per-(repo, PR, SHA) guarantee holds permanently.  A new run is
        only possible on a new head SHA (or via an explicit manual retry of the
        same run through the UI/API, which reuses the existing run record).
        """
        run.touch()
        doc = self._to_doc(run)
        doc.pop("_id")
        for name in OWNERSHIP_FIELDS:
            doc.pop(name, None)
        result = await self._collection.update_one(
            {"_id": run.id, "epoch": _epoch_filter(run.epoch)}, {"$set": doc},
        )
        if result.matched_count:
            return
        current = await self._collection.find_one({"_id": run.id}, {"epoch": 1})
        if current is None:
            try:
                await self._collection.insert_one(self._to_doc(run))
                return
            except DuplicateKeyError:
                current = await self._collection.find_one({"_id": run.id}, {"epoch": 1}) or {}
        raise StaleRunWriteError(run.id, run.epoch, (current or {}).get("epoch"))

    async def find_by_pr_head_key(self, graph_id: str, pr_head_dedup_key: str) -> GraphRun | None:
        """Return an existing run for *(graph_id, pr_head_dedup_key)*, or ``None``.

        Used by the event router and sweeper to short-circuit before expensive
        API calls when a run already exists for the same (repo, PR, SHA).
        The key is permanent — it is never unset, even on terminal states —
        so this returns non-None for completed, failed, and cancelled runs too.
        A new run is only possible on a different head SHA.
        """
        doc = await self._collection.find_one(
            {"graph_id": graph_id, "pr_head_dedup_key": pr_head_dedup_key},
            {"_id": 1, "graph_id": 1, "status": 1, "pr_head_dedup_key": 1},
        )
        return self._from_doc(doc) if doc is not None else None

    async def find_active_for_pr(self, graph_id: str, repo: str, pr_number: Any) -> GraphRun | None:
        """An unfinished run of *graph_id* for pull request *repo*#*pr_number*
        at any head SHA, or ``None``.

        A workflow that pushes to the pull request it works on (an autodev
        coder) moves its head; without this the new head would start a second
        run beside the one still working on it.
        """
        prefix = re.escape(f"{repo}:{pr_number}:")
        doc = await self._collection.find_one(
            {"graph_id": graph_id, "pr_head_dedup_key": {"$regex": f"^{prefix}"},
             "status": {"$in": list(INCOMPLETE_STATUSES)}},
            {"_id": 1, "graph_id": 1, "status": 1, "pr_head_dedup_key": 1},
        )
        return self._from_doc(doc) if doc is not None else None

    async def add_runner_workspace(self, run_id: str, rec: RunnerWorkspace) -> None:
        """Append a runner-workspace record if not already present for (runner_id, dir).

        Uses a filtered ``$push`` so it is safe to call concurrently with
        ``update()`` — this field is excluded from every full-document write.
        """
        doc = rec.model_dump(mode="python")
        # Only push when no existing entry matches (runner_id, dir).
        await self._collection.update_one(
            {
                "_id": run_id,
                "runner_workspaces": {
                    "$not": {"$elemMatch": {"runner_id": rec.runner_id, "dir": rec.dir}},
                },
            },
            {"$push": {"runner_workspaces": doc}},
        )

    async def remove_runner_workspaces(self, run_id: str, pairs: list[tuple[str, str]]) -> None:
        """Remove runner-workspace records matching *(runner_id, dir)* pairs.

        Uses ``$pull`` — safe to call concurrently with ``update()``.
        """
        if not pairs:
            return
        conditions = [{"runner_id": rid, "dir": d} for rid, d in pairs]
        await self._collection.update_one(
            {"_id": run_id},
            {"$pull": {"runner_workspaces": {"$or": conditions}}},
        )

    async def unset_state_keys(self, run_id: str, keys: list[str]) -> None:
        """Atomically remove specific ``state.<key>`` entries via ``$unset``.

        Keys that contain ``'.'`` cannot be represented as unambiguous MongoDB
        dotted paths (e.g. ``state.fix-mcp-2.3.0`` would be mis-parsed) and are
        skipped with a warning.  For those entries the proxy's own periodic
        ``workspace_autoclean_days`` sweep is the backstop.
        """
        safe_keys = [k for k in keys if "." not in k]
        skipped = set(keys) - set(safe_keys)
        if skipped:
            logger.warning("run %s: skipping atomic $unset for state keys containing '.': %s",
                           run_id, sorted(skipped))
        if not safe_keys:
            return
        unset_doc = {f"state.{k}": "" for k in safe_keys}
        await self._collection.update_one({"_id": run_id}, {"$unset": unset_doc})

    # ── ownership (app.application.run_ownership) ───────────────────────────

    async def acquire_ownership(
        self, run_id: str, owner_id: str, epoch: int, ttl_s: float, *, force: bool = False,
    ) -> OwnershipToken | None:
        """Become the run's owner, bumping its epoch; None when that is not possible.

        Possible when the run is still incomplete, still at *epoch* (the copy
        the caller holds is current), and nobody else holds a live lease on it.
        *force* (terminate) skips the epoch and lease checks: whoever held the
        run loses it, and its next write or heartbeat fails.
        """
        now = _utcnow()
        query: dict[str, Any] = {"_id": run_id, "status": {"$in": list(INCOMPLETE_STATUSES)}}
        if not force:
            query["epoch"] = _epoch_filter(epoch)
            query["$or"] = [
                {"owner_id": None},
                {"owner_id": owner_id},
                {"lease_expires_at": {"$lt": now}},
            ]
        doc = await self._collection.find_one_and_update(
            query,
            {
                "$inc": {"epoch": 1},
                "$set": {
                    "owner_id": owner_id,
                    "lease_expires_at": now + timedelta(seconds=ttl_s),
                    "heartbeat_at": now,
                },
            },
            projection={"owner_id": 1, "epoch": 1, "lease_expires_at": 1},
            return_document=ReturnDocument.AFTER,
        )
        if doc is None:
            return None
        return OwnershipToken(run_id, doc.get("owner_id"), int(doc.get("epoch") or 0), doc.get("lease_expires_at"))

    async def renew_ownership(self, run_id: str, owner_id: str, epoch: int, ttl_s: float) -> bool:
        """Heartbeat: push the lease forward; False when the run is no longer ours."""
        now = _utcnow()
        result = await self._collection.update_one(
            {"_id": run_id, "owner_id": owner_id, "epoch": epoch},
            {"$set": {"lease_expires_at": now + timedelta(seconds=ttl_s), "heartbeat_at": now}},
        )
        return result.matched_count == 1

    async def release_ownership(self, run_id: str, owner_id: str, epoch: int, *, expire_only: bool = False) -> bool:
        """Let go of the run.

        Normally the owner is cleared: the run paused or finished, and the next
        resume (on any replica) claims it afresh. *expire_only* keeps the owner
        but ends the lease now, so a peer's takeover sweeper claims the run on
        its next pass (shutdown, hand-over).
        """
        if expire_only:
            update: dict[str, Any] = {"$set": {"lease_expires_at": _utcnow() - timedelta(seconds=1)}}
        else:
            update = {"$set": {"owner_id": None, "lease_expires_at": None}}
        result = await self._collection.update_one(
            {"_id": run_id, "owner_id": owner_id, "epoch": epoch}, update,
        )
        return result.matched_count == 1

    async def get_ownership(self, run_id: str) -> OwnershipState | None:
        doc = await self._collection.find_one(
            {"_id": run_id}, {"status": 1, "owner_id": 1, "epoch": 1, "lease_expires_at": 1},
        )
        if doc is None:
            return None
        return OwnershipState(
            run_id, doc.get("status", ""), doc.get("owner_id"), int(doc.get("epoch") or 0),
            doc.get("lease_expires_at"),
        )

    @staticmethod
    def _takeover_query(now: datetime, unowned_grace_s: float) -> dict[str, Any]:
        """Running workflow runs nobody executes any more.

        A lease that ran out, or (runs written before ownership existed, and a
        resume that set ``running`` but never got to claim the run) no lease
        at all and no write for *unowned_grace_s*. Job attempts are closed
        with their parent, never taken over on their own.
        """
        return {
            "status": "running",
            "kind": {"$ne": "job"},
            "$or": [
                {"lease_expires_at": {"$lt": now}},
                {
                    "lease_expires_at": None,
                    "updated_at": {"$lt": now - timedelta(seconds=unowned_grace_s)},
                },
            ],
        }

    async def list_takeover_candidates(self, unowned_grace_s: float, limit: int = 20) -> list[RecoveryCandidate]:
        cursor = self._collection.find(
            self._takeover_query(_utcnow(), unowned_grace_s), _CANDIDATE_PROJECTION,
        ).sort("updated_at", 1).limit(limit)
        return [_candidate(d) for d in await cursor.to_list(length=None)]

    async def claim_for_takeover(
        self, run_id: str, owner_id: str, ttl_s: float, unowned_grace_s: float,
    ) -> GraphRun | None:
        """Take over an abandoned running run, and count the recovery.

        One atomic step: the run must still be abandoned (see
        ``_takeover_query``), its epoch goes up (fencing out the previous
        owner should it still be alive), this process becomes the owner, and
        ``recovery_attempts`` goes up for the crash-loop guard. Returns the
        run in full, None when another replica got there first.
        """
        now = _utcnow()
        query = {"_id": run_id, **self._takeover_query(now, unowned_grace_s)}
        doc = await self._collection.find_one_and_update(
            query,
            {
                "$inc": {"epoch": 1, "recovery_attempts": 1},
                "$set": {
                    "owner_id": owner_id,
                    "lease_expires_at": now + timedelta(seconds=ttl_s),
                    "heartbeat_at": now,
                    "last_recovery_at": now,
                },
            },
            return_document=ReturnDocument.AFTER,
        )
        return self._from_doc(doc) if doc else None

    async def list_open_job_runs(self, parent_run_id: str | None = None, limit: int = 200) -> list[RecoveryCandidate]:
        """Incomplete dynamic job attempts (of one parent, or all)."""
        query: dict[str, Any] = {"kind": "job", "status": {"$in": list(INCOMPLETE_STATUSES)}}
        if parent_run_id is not None:
            query["parent_run_id"] = parent_run_id
        cursor = self._collection.find(query, _CANDIDATE_PROJECTION).limit(limit)
        return [_candidate(d) for d in await cursor.to_list(length=None)]

    async def get_status(self, run_id: str) -> str | None:
        doc = await self._collection.find_one({"_id": run_id}, {"status": 1})
        return doc.get("status") if doc else None

    async def close_job_run(self, run_id: str, error: str) -> bool:
        """Cancel an incomplete job attempt and fence out whoever ran it."""
        result = await self._collection.update_one(
            {"_id": run_id, "status": {"$in": list(INCOMPLETE_STATUSES)}},
            {
                "$inc": {"epoch": 1},
                "$set": {
                    "status": "cancelled",
                    "state.error": mask_secrets(error),
                    "owner_id": None,
                    "lease_expires_at": None,
                    "agent_url": None,
                    "updated_at": _utcnow(),
                },
            },
        )
        return result.modified_count == 1

    async def count_incomplete_by_trigger_prefix(self, graph_id: str, prefix: str) -> int:
        """Incomplete runs of *graph_id* whose trigger_message_id starts with *prefix*."""
        import re

        return await self._collection.count_documents({
            "graph_id": graph_id,
            "trigger_message_id": {"$regex": "^" + re.escape(prefix)},
            "status": {"$in": list(INCOMPLETE_STATUSES)},
        })

    async def get(self, run_id: str) -> GraphRun | None:
        doc = await self._collection.find_one({"_id": run_id})
        return self._from_doc(doc) if doc else None

    async def claim_for_resume(self, run_id: str) -> GraphRun | None:
        """Atomically flip status waiting_approval → running.

        Returns the updated run when the swap succeeds, otherwise None.
        Without this guard the /approve and /reject handlers had a TOCTOU
        race: two near-simultaneous clicks would both read status=
        waiting_approval and both schedule their own resume task on the
        same langgraph runner, which corrupted state and observably left
        the run stuck back at waiting_approval after the user had clicked
        through.
        """
        doc = await self._collection.find_one_and_update(
            {"_id": run_id, "status": "waiting_approval"},
            {"$set": {"status": "running", "updated_at": datetime.now(timezone.utc)}},
            return_document=ReturnDocument.AFTER,
        )
        return self._from_doc(doc) if doc else None

    async def claim_quota_resume(self, run_id: str) -> GraphRun | None:
        """Atomically flip status waiting_quota → running (the quota queue resumes the run).

        None when the run is not waiting for quota any more (terminated, or
        resumed by another replica): the caller must not execute it.
        """
        doc = await self._collection.find_one_and_update(
            {"_id": run_id, "status": "waiting_quota"},
            {"$set": {"status": "running", "updated_at": datetime.now(timezone.utc)}},
            return_document=ReturnDocument.AFTER,
        )
        return self._from_doc(doc) if doc else None

    async def find_by_ask_context_ts(self, thread_ts: str) -> GraphRun | None:
        doc = await self._collection.find_one({
            "status": "waiting_approval",
            "state._slack_ask_context_ts": thread_ts,
        })
        return self._from_doc(doc) if doc else None

    async def list_incomplete(self) -> list[GraphRun]:
        cursor = self._collection.find({"status": {"$in": list(INCOMPLETE_STATUSES)}})
        docs = await cursor.to_list(length=None)
        return [self._from_doc(doc) for doc in docs]

    async def list_recovery_candidates(self, statuses: tuple[str, ...] = INCOMPLETE_STATUSES) -> list[RecoveryCandidate]:
        """Incomplete runs, projected down to what startup recovery decides on.

        Startup used to load every incomplete run in full at once; one of them
        can be close to Mongo's 16 MB limit. Recovery now reads this light
        list, decides per run, and loads a single full document at a time.
        """
        cursor = self._collection.find(
            {"status": {"$in": list(statuses)}}, _CANDIDATE_PROJECTION,
        ).sort("created_at", 1)
        docs = await cursor.to_list(length=None)
        return [_candidate(d) for d in docs]

    async def begin_recovery(self, run_id: str) -> GraphRun | None:
        """Record a startup recovery attempt, then return the run in full.

        The ``$inc`` is committed before the caller resumes anything, so the
        count survives the process being killed mid-resume (OOMKill,
        DocumentTooLarge crash loop). Atomic, and does not rewrite the
        (possibly huge) document. Returns None when the run is no longer
        incomplete.
        """
        doc = await self._collection.find_one_and_update(
            {"_id": run_id, "status": {"$in": list(INCOMPLETE_STATUSES)}},
            {
                "$inc": {"recovery_attempts": 1},
                "$set": {"last_recovery_at": datetime.now(timezone.utc)},
            },
            return_document=ReturnDocument.AFTER,
        )
        return self._from_doc(doc) if doc else None

    async def reset_recovery_attempts(self, run_id: str) -> None:
        await self._collection.update_one({"_id": run_id}, {"$set": {"recovery_attempts": 0}})

    async def fail_incomplete(self, run_id: str, error: str) -> bool:
        """Mark an incomplete run failed without loading or rewriting it.

        Used for runs too dangerous to load and resume. Returns True when the
        run was still incomplete and is now failed. The epoch goes up and the
        owner is cleared, so a replica still executing the run stops at its
        next write.
        """
        result = await self._collection.update_one(
            {"_id": run_id, "status": {"$in": list(INCOMPLETE_STATUSES)}},
            {
                "$inc": {"epoch": 1},
                "$set": {
                    "status": "failed",
                    "state.error": mask_secrets(error),
                    "agent_url": None,
                    "owner_id": None,
                    "lease_expires_at": None,
                    "updated_at": datetime.now(timezone.utc),
                },
            },
        )
        return result.modified_count == 1

    def _build_run_query(
        self,
        workflow_id: str | None = None,
        status: str | None = None,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
    ) -> dict:
        # Dynamic-workflow job attempts are runs of their own, but belong to
        # their parent's DAG, not to the run list.
        query: dict = {"kind": {"$ne": "job"}}
        if workflow_id and not exclude_workflow_ids:
            query["graph_id"] = workflow_id
        elif exclude_workflow_ids and not workflow_id:
            query["graph_id"] = {"$nin": exclude_workflow_ids}
        elif workflow_id and exclude_workflow_ids:
            query["$and"] = [
                {"graph_id": workflow_id},
                {"graph_id": {"$nin": exclude_workflow_ids}},
            ]
        if status:
            query["status"] = status
        if search:
            query["user_request"] = {"$regex": search, "$options": "i"}
        return query

    async def list_recent(
        self,
        limit: int = 50,
        offset: int = 0,
        workflow_id: str | None = None,
        status: str | None = None,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
        summary: bool = False,
    ) -> list[GraphRun]:
        """Newest-first page of runs.

        With ``summary`` the per-step payloads stay in the database and the
        returned runs carry their model defaults for those fields. A caller
        that renders one run in full asks for it by id instead.
        """
        query = self._build_run_query(workflow_id, status, search, exclude_workflow_ids)
        projection = _LIST_PROJECTION if summary else None
        cursor = (
            self._collection.find(query, projection)
            .sort("created_at", -1)
            .skip(offset)
            .limit(limit)
        )
        docs = await cursor.to_list(length=None)
        return [self._from_doc(doc) for doc in docs]

    async def count_recent(
        self,
        workflow_id: str | None = None,
        status: str | None = None,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
    ) -> int:
        query = self._build_run_query(workflow_id, status, search, exclude_workflow_ids)
        return await self._collection.count_documents(query)

    async def list_groups(
        self,
        limit: int = 20,
        offset: int = 0,
        search: str | None = None,
        exclude_workflow_ids: list[str] | None = None,
    ) -> tuple[list[dict[str, Any]], int]:
        """Runs grouped by workflow, the group with the newest run first.

        Each group: ``workflow_id``, ``latest_id`` (its newest run), ``total``
        and the counts ``completed``, ``failed`` and ``running`` (running,
        waiting for approval or for an agent). Returns ``(groups, number of
        groups)``.
        """
        query = self._build_run_query(None, None, search, exclude_workflow_ids)

        def count(statuses: tuple[str, ...]) -> dict[str, Any]:
            return {"$sum": {"$cond": [{"$in": ["$status", list(statuses)]}, 1, 0]}}

        pipeline: list[dict[str, Any]] = [
            {"$match": query},
            {"$sort": {"created_at": -1}},
            {"$group": {
                "_id": "$graph_id",
                "latest_id": {"$first": "$_id"},
                "latest_at": {"$first": "$created_at"},
                "total": {"$sum": 1},
                "completed": count(("completed",)),
                "failed": count(("failed",)),
                "running": count(INCOMPLETE_STATUSES),
            }},
            {"$sort": {"latest_at": -1, "_id": 1}},
            {"$facet": {
                "page": [{"$skip": max(offset, 0)}, {"$limit": max(limit, 1)}],
                "count": [{"$count": "n"}],
            }},
        ]
        result = await self._collection.aggregate(pipeline, allowDiskUse=True).to_list(length=1)
        facet = result[0] if result else {"page": [], "count": []}
        groups = [
            {
                "workflow_id": g["_id"],
                "latest_id": g["latest_id"],
                "total": g["total"],
                "completed": g["completed"],
                "failed": g["failed"],
                "running": g["running"],
            }
            for g in facet.get("page", [])
        ]
        total = facet["count"][0]["n"] if facet.get("count") else 0
        return groups, total

    async def get_summaries(self, run_ids: list[str]) -> list[GraphRun]:
        """The runs with these ids as the list endpoint reads them (no per-step payloads)."""
        if not run_ids:
            return []
        docs = await self._collection.find({"_id": {"$in": run_ids}}, _LIST_PROJECTION).to_list(length=None)
        return [self._from_doc(doc) for doc in docs]

    @staticmethod
    def _to_doc(run: GraphRun) -> dict[str, Any]:
        data = run.model_dump(mode="python")
        data["_id"] = data.pop("id")
        # runner_workspaces is managed exclusively by add_runner_workspace /
        # remove_runner_workspaces ($push / $pull); a full-document update()
        # must never clobber it, so we exclude it here.
        data.pop("runner_workspaces", None)
        # Run documents are what GET /runs hands back: no backend secret value
        # is stored in one. The definition snapshot is left alone -- it is a
        # copy of the stored definition, which a resume rebuilds the graph from.
        definition = data.pop("workflow_definition", None)
        data = mask_secrets(data)
        data["workflow_definition"] = definition
        return data

    @staticmethod
    def _from_doc(doc: dict[str, Any]) -> GraphRun:
        data = dict(doc)
        data["id"] = data.pop("_id")
        return GraphRun.model_validate(data)


    async def delete(self, run_id: str) -> None:
        await self._collection.delete_one({"_id": run_id})

    async def set_dynamic(
        self, run_id: str, step_id: str, data: dict[str, Any], epoch: int | None = None,
    ) -> None:
        """Write one dynamic step's DAG without touching the rest of the run.

        With *epoch*, fenced like ``update``: ``StaleRunWriteError`` when the
        run changed hands since.
        """
        query: dict[str, Any] = {"_id": run_id}
        if epoch is not None:
            query["epoch"] = _epoch_filter(epoch)
        result = await self._collection.update_one(
            query, {"$set": {f"dynamic.{step_id}": mask_secrets(data)}}
        )
        if epoch is not None and not result.matched_count:
            current = await self._collection.find_one({"_id": run_id}, {"epoch": 1})
            if current is not None:
                raise StaleRunWriteError(run_id, epoch, current.get("epoch"))

    async def set_pause(self, run_id: str, pause: dict[str, Any] | None, epoch: int | None = None) -> None:
        """Write (or with None clear) the run's usage-limit pause, nothing else.

        Fenced on *epoch* like ``set_dynamic``.
        """
        query: dict[str, Any] = {"_id": run_id}
        if epoch is not None:
            query["epoch"] = _epoch_filter(epoch)
        result = await self._collection.update_one(query, {"$set": {"pause": pause}})
        if epoch is not None and not result.matched_count:
            current = await self._collection.find_one({"_id": run_id}, {"epoch": 1})
            if current is not None:
                raise StaleRunWriteError(run_id, epoch, current.get("epoch"))

    async def list_children(self, parent_run_id: str) -> list[GraphRun]:
        """Dynamic job attempts spawned by *parent_run_id* (summary projection)."""
        cursor = self._collection.find(
            {"parent_run_id": parent_run_id, "kind": "job"},
            {"step_inputs": 0, "routing_log": 0, "trace_data": 0},
        )
        docs = await cursor.to_list(length=None)
        return [self._from_doc(doc) for doc in docs]


_PVC_COLLECTION = "pvc_leases"


class MongoPvcLeaseRepository:
    def __init__(self, collection) -> None:
        self._col = collection

    async def save(self, lease: dict) -> None:
        await self._col.replace_one({"_id": lease["pvc_name"]}, {**lease, "_id": lease["pvc_name"]}, upsert=True)

    async def get_expired(self, now) -> list[dict]:
        cursor = self._col.find({"expires_at": {"$lte": now}})
        return await cursor.to_list(length=1000)

    async def delete(self, pvc_name: str) -> None:
        await self._col.delete_one({"_id": pvc_name})

    async def delete_by_run(self, run_id: str) -> list[dict]:
        docs = await self._col.find({"run_id": run_id}).to_list(length=100)
        if docs:
            await self._col.delete_many({"run_id": run_id})
        return docs


_AGENT_TASK_COLLECTION = "agent_tasks"


class MongoAgentTaskRepository:
    def __init__(self, collection: AsyncIOMotorCollection) -> None:
        self._col = collection

    async def save_task(self, task: dict[str, Any]) -> None:
        """Upsert a task doc.

        Uses disjoint ``$setOnInsert``/``$set`` operators so a re-entrant call
        with the same ``_id`` (e.g. the warm-reuse or idle-resend path) can
        update mutable fields like ``input``/``status`` without clobbering
        fields that must only be set once on creation (``outputs``,
        ``loop_count``, ``created_at``, etc). Mongo raises
        ConflictingUpdateOperators if the same field appears in both operators,
        so each field present in *task* is routed to exactly one of them.
        """
        _insert_only_keys = {"run_id", "step_id", "agent_id", "created_at", "max_loops", "outputs", "loop_count"}
        set_on_insert: dict[str, Any] = {}
        set_fields: dict[str, Any] = {}
        task = mask_secrets(task)
        for key, value in task.items():
            if key == "_id":
                continue
            if key in _insert_only_keys:
                set_on_insert[key] = value
            else:
                set_fields[key] = value
        set_on_insert.setdefault("outputs", [])
        set_on_insert.setdefault("loop_count", 0)

        update: dict[str, Any] = {}
        if set_on_insert:
            update["$setOnInsert"] = set_on_insert
        if set_fields:
            update["$set"] = set_fields
        await self._col.update_one({"_id": task["_id"]}, update, upsert=True)

    async def get_task(self, task_id: str) -> dict[str, Any] | None:
        return await self._col.find_one({"_id": task_id})

    async def update_task(self, task_id: str, fields: dict[str, Any]) -> None:
        fields = dict(mask_secrets(fields))
        fields["updated_at"] = datetime.now(timezone.utc)
        await self._col.update_one({"_id": task_id}, {"$set": fields})

    async def append_outputs(self, task_id: str, outputs: list[dict]) -> None:
        if outputs:
            await self._col.update_one(
                {"_id": task_id},
                {"$push": {"outputs": {"$each": mask_secrets(outputs)}}, "$set": {"updated_at": datetime.now(timezone.utc)}},
            )

    async def list_running_tasks(self) -> list[dict[str, Any]]:
        cursor = self._col.find({"status": {"$in": ["pending", "running"]}})
        return await cursor.to_list(length=None)

    async def list_stale_tasks(self, cutoff: datetime) -> list[dict[str, Any]]:
        cursor = self._col.find({
            "status": {"$in": ["pending", "running"]},
            "updated_at": {"$lt": cutoff},
        })
        return await cursor.to_list(length=None)


_WARM_POD_COLLECTION = "warm_pods"


@dataclass
class WarmPodRecord:
    run_id: str
    agent_id: str
    agent_url: str
    release_name: str
    created_at: datetime
    expires_at: datetime

    def to_doc(self) -> dict:
        return {
            "_id": f"{self.run_id}|{self.agent_id}",
            "run_id": self.run_id,
            "agent_id": self.agent_id,
            "agent_url": self.agent_url,
            "release_name": self.release_name,
            "created_at": self.created_at,
            "expires_at": self.expires_at,
        }

    @classmethod
    def from_doc(cls, doc: dict) -> "WarmPodRecord":
        return cls(
            run_id=doc["run_id"],
            agent_id=doc["agent_id"],
            agent_url=doc["agent_url"],
            release_name=doc["release_name"],
            created_at=doc["created_at"],
            expires_at=doc["expires_at"],
        )


class MongoWarmPodRepository:
    def __init__(self, collection: AsyncIOMotorCollection) -> None:
        self._col = collection

    async def get(self, run_id: str, agent_id: str) -> WarmPodRecord | None:
        doc = await self._col.find_one({"_id": f"{run_id}|{agent_id}"})
        return WarmPodRecord.from_doc(doc) if doc else None

    async def upsert(self, record: WarmPodRecord) -> None:
        await self._col.replace_one(
            {"_id": f"{record.run_id}|{record.agent_id}"},
            record.to_doc(),
            upsert=True,
        )

    async def delete(self, run_id: str, agent_id: str) -> None:
        await self._col.delete_one({"_id": f"{run_id}|{agent_id}"})

    async def delete_by_run(self, run_id: str) -> None:
        await self._col.delete_many({"run_id": run_id})

    async def list_expired(self, now: datetime) -> list[WarmPodRecord]:
        cursor = self._col.find({"expires_at": {"$lte": now}})
        docs = await cursor.to_list(length=None)
        return [WarmPodRecord.from_doc(d) for d in docs]


class MongoClientProvider:
    _COLLECTION = "graph_runs"

    def __init__(self, settings: Settings) -> None:
        self._settings = settings
        self._client: AsyncIOMotorClient | None = None

    def get_repository(self) -> MongoGraphRunRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoGraphRunRepository(db[self._COLLECTION])

    def get_pvc_lease_repository(self) -> MongoPvcLeaseRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoPvcLeaseRepository(db[_PVC_COLLECTION])

    def get_agent_task_repository(self) -> MongoAgentTaskRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoAgentTaskRepository(db[_AGENT_TASK_COLLECTION])

    def get_warm_pod_repository(self) -> MongoWarmPodRepository:
        if self._client is None:
            self._client = AsyncIOMotorClient(self._settings.resolved_mongodb_uri())
        db = self._client[self._settings.mongodb_database]
        return MongoWarmPodRepository(db[_WARM_POD_COLLECTION])

    async def close(self) -> None:
        if self._client is not None:
            self._client.close()
            self._client = None
