"""Persistence of runtime quota locks and their queues (``quota_locks`` collection).

One document per runtime key (see :class:`~app.domain.models.quota_lock.QuotaLock`).
Every write is a single-document atomic update, so replicas never both
resume the same queued run: :meth:`QuotaLockStore.claim_next` moves the head
of the queue to ``active`` only when nobody is active.
"""
from __future__ import annotations

import copy
import datetime as dt
from abc import ABC, abstractmethod
from typing import Any

from app.domain.models.quota_lock import QuotaLock, QuotaQueueEntry

COLLECTION = "quota_locks"


def _now() -> dt.datetime:
    from app.infrastructure.orchestration.usage_limits import clock

    return clock().now()


def _entry(run_id: str, step_id: str, now: dt.datetime) -> dict[str, Any]:
    return {"run_id": run_id, "step_id": step_id, "enqueued_at": now}


def _lock_fields(locked_until: dt.datetime, kind: str, message: str, resets_at: dt.datetime | None,
                 now: dt.datetime) -> dict[str, Any]:
    return {"locked_until": locked_until, "kind": kind, "message": message[:500], "resets_at": resets_at,
            "confirmed": False, "updated_at": now}


def _insert(queue: list[dict[str, Any]], entry: dict[str, Any]) -> list[dict[str, Any]]:
    """*queue* with *entry* in its place: ordered by when each run first waited (stable)."""
    return sorted([*queue, entry], key=lambda e: (e["enqueued_at"], e["run_id"]))


def _defaults(now: dt.datetime) -> dict[str, Any]:
    """Pipeline ``$set`` stages that fill a new (upserted) lock document, keeping an existing one's values."""
    return {
        "locked_until": {"$ifNull": ["$locked_until", None]},
        "kind": {"$ifNull": ["$kind", "usage_limit"]},
        "message": {"$ifNull": ["$message", ""]},
        "resets_at": {"$ifNull": ["$resets_at", None]},
        "since": {"$ifNull": ["$since", now]},
        "probes": {"$ifNull": ["$probes", 0]},
        "active": {"$ifNull": ["$active", None]},
        "confirmed": {"$ifNull": ["$confirmed", False]},
        "queue": {"$ifNull": ["$queue", []]},
        "updated_at": now,
    }


class QuotaLockStore(ABC):
    async def ensure_indexes(self) -> None:  # noqa: B027 - optional hook
        return None

    @abstractmethod
    async def get(self, key: str) -> QuotaLock | None: ...

    @abstractmethod
    async def list(self) -> list[QuotaLock]: ...

    @abstractmethod
    async def lock(
        self, key: str, *, locked_until: dt.datetime, kind: str, message: str, resets_at: dt.datetime | None,
        run_id: str | None = None, step_id: str | None = None, since: dt.datetime | None = None,
    ) -> None:
        """Mark *key* out of quota until *locked_until* (not confirmed back any more).

        With *run_id*: the run waits for it. The active run (the probe) goes
        back to the head of the queue; any other run is queued (once) at its
        place: by *since*, when it first waited, else at the end.
        """

    @abstractmethod
    async def enqueue(self, key: str, run_id: str, step_id: str, since: dt.datetime | None = None) -> None:
        """Queue *run_id* on *key* (once), ordered by *since* (when it first waited; default now)."""

    @abstractmethod
    async def requeue_front(
        self, key: str, run_id: str, step_id: str, enqueued_at: dt.datetime | None = None,
    ) -> None:
        """Put *run_id* back in the queue (a resume that did not take place) at its place by
        *enqueued_at* (when it first waited; default now)."""

    @abstractmethod
    async def claim_next(self, key: str, now: dt.datetime) -> QuotaQueueEntry | None:
        """Make the queue's head active when the lock is due and nobody is active."""

    @abstractmethod
    async def claim_all(self, key: str, now: dt.datetime) -> list[QuotaQueueEntry]:
        """Take the whole queue, in order, when the quota is known to be back
        (due, and a reset time or confirmed) and no probe is out."""

    @abstractmethod
    async def release(self, key: str, run_id: str, *, answered: bool = True) -> None:
        """*run_id*'s step on the runtime is over. If it was the probe and the
        runtime *answered*, the lock is lifted and confirmed; a probe that failed
        for another reason only stops being active. Removes an idle lock."""

    @abstractmethod
    async def clear_active(self, key: str, run_id: str) -> None:
        """Drop *run_id* as active without lifting the lock (it stopped)."""

    @abstractmethod
    async def remove(self, key: str, run_id: str) -> None:
        """Drop *run_id* from the queue (it stopped waiting)."""

    @abstractmethod
    async def unlock(self, key: str, now: dt.datetime) -> bool:
        """The quota is back (credits were added): due now and confirmed; False when there is no lock."""

    @abstractmethod
    async def delete_if_idle(self, key: str, now: dt.datetime) -> None: ...


class InMemoryQuotaLockStore(QuotaLockStore):
    """For tests and deployments without MongoDB (one process)."""

    def __init__(self) -> None:
        self.docs: dict[str, dict[str, Any]] = {}

    def _doc(self, key: str, now: dt.datetime) -> dict[str, Any]:
        return self.docs.setdefault(key, {
            "locked_until": None, "kind": "usage_limit", "message": "", "resets_at": None, "since": now,
            "probes": 0, "active": None, "confirmed": False, "queue": [], "updated_at": now,
        })

    async def get(self, key: str) -> QuotaLock | None:
        doc = self.docs.get(key)
        return QuotaLock(key=key, **copy.deepcopy(doc)) if doc is not None else None

    async def list(self) -> list[QuotaLock]:
        return [QuotaLock(key=k, **copy.deepcopy(d)) for k, d in sorted(self.docs.items())]

    async def lock(self, key, *, locked_until, kind, message, resets_at, run_id=None, step_id=None, since=None) -> None:
        now = _now()
        doc = self._doc(key, now)
        doc.update(_lock_fields(locked_until, kind, message, resets_at, now))
        if run_id is None:
            return
        active = doc.get("active")
        if active is not None and active["run_id"] == run_id:
            doc["active"] = None
            doc["probes"] = int(doc.get("probes") or 0) + 1
            doc["queue"] = _insert(doc["queue"], {**active, "step_id": step_id or active["step_id"]})
        elif not any(e["run_id"] == run_id for e in doc["queue"]):
            doc["queue"] = _insert(doc["queue"], _entry(run_id, step_id or "", since or now))

    async def enqueue(self, key: str, run_id: str, step_id: str, since: dt.datetime | None = None) -> None:
        now = _now()
        doc = self._doc(key, now)
        active = doc.get("active")
        if active is not None and active["run_id"] == run_id:
            return
        if not any(e["run_id"] == run_id for e in doc["queue"]):
            doc["queue"] = _insert(doc["queue"], _entry(run_id, step_id, since or now))

    async def requeue_front(self, key: str, run_id: str, step_id: str, enqueued_at=None) -> None:
        now = _now()
        doc = self._doc(key, now)
        if doc.get("active") and doc["active"]["run_id"] == run_id:
            doc["active"] = None
        doc["queue"] = _insert(
            [e for e in doc["queue"] if e["run_id"] != run_id], _entry(run_id, step_id, enqueued_at or now),
        )

    async def claim_next(self, key: str, now: dt.datetime) -> QuotaQueueEntry | None:
        doc = self.docs.get(key)
        if doc is None or doc.get("active") is not None or not doc["queue"]:
            return None
        if doc.get("locked_until") is not None and doc["locked_until"] > now:
            return None
        head = doc["queue"].pop(0)
        doc["active"] = {**head}
        doc["updated_at"] = now
        return QuotaQueueEntry(**head)

    async def claim_all(self, key: str, now: dt.datetime) -> list[QuotaQueueEntry]:
        doc = self.docs.get(key)
        if doc is None or doc.get("active") is not None or not doc["queue"]:
            return []
        if doc.get("locked_until") is not None and doc["locked_until"] > now:
            return []
        if not (doc.get("confirmed") or doc.get("resets_at") is not None):
            return []
        entries, doc["queue"] = doc["queue"], []
        doc["updated_at"] = now
        return [QuotaQueueEntry(**e) for e in entries]

    async def release(self, key: str, run_id: str, *, answered: bool = True) -> None:
        doc = self.docs.get(key)
        if doc is None:
            return
        now = _now()
        if doc.get("active") is not None and doc["active"]["run_id"] == run_id:
            doc["active"] = None
            if not answered:
                await self.delete_if_idle(key, now)
                return
            # A lock set after it was claimed (another run hit the limit) stays.
            if doc.get("locked_until") is None or doc["locked_until"] <= now:
                doc["locked_until"] = None
                doc["confirmed"] = True  # the probe went through
            doc["probes"] = 0
        await self.delete_if_idle(key, now)

    async def clear_active(self, key: str, run_id: str) -> None:
        doc = self.docs.get(key)
        if doc is not None and doc.get("active") is not None and doc["active"]["run_id"] == run_id:
            doc["active"] = None

    async def remove(self, key: str, run_id: str) -> None:
        doc = self.docs.get(key)
        if doc is not None:
            doc["queue"] = [e for e in doc["queue"] if e["run_id"] != run_id]

    async def unlock(self, key: str, now: dt.datetime) -> bool:
        doc = self.docs.get(key)
        if doc is None:
            return False
        doc["locked_until"] = now
        doc["confirmed"] = True
        doc["updated_at"] = now
        return True

    async def delete_if_idle(self, key: str, now: dt.datetime) -> None:
        doc = self.docs.get(key)
        if doc is None:
            return
        limited = doc.get("locked_until") is not None and doc["locked_until"] > now
        if doc.get("active") is None and not doc["queue"] and not limited:
            del self.docs[key]


class MongoQuotaLockStore(QuotaLockStore):
    def __init__(self, uri: str, database: str, collection: str = COLLECTION) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][collection]

    @staticmethod
    def _lock(doc: dict[str, Any]) -> QuotaLock:
        data = dict(doc)
        key = data.pop("_id")
        return QuotaLock(key=key, **data)

    async def get(self, key: str) -> QuotaLock | None:
        doc = await self._col.find_one({"_id": key})
        return self._lock(doc) if doc else None

    async def list(self) -> list[QuotaLock]:
        cursor = self._col.find({}).sort("_id", 1)
        return [self._lock(doc) for doc in await cursor.to_list(length=None)]

    async def lock(self, key, *, locked_until, kind, message, resets_at, run_id=None, step_id=None, since=None) -> None:
        now = _now()
        fields = {k: {"$literal": v} for k, v in _lock_fields(locked_until, kind, message, resets_at, now).items()}
        # One atomic upsert: a concurrent delete_if_idle cannot drop the lock
        # between creating the document and setting it.
        await self._col.update_one({"_id": key}, [{"$set": {**_defaults(now), **fields}}], upsert=True)
        if run_id is None:
            return
        # The active run probed and hit the limit again: back to its place (it
        # waited longest, so normally the head).
        moved = await self._col.update_one(
            {"_id": key, "active.run_id": run_id},
            [{"$set": {
                "queue": {"$sortArray": {"input": {"$concatArrays": [
                    [{"$mergeObjects": ["$active", {"step_id": step_id} if step_id else {}]}],
                    {"$filter": {"input": "$queue", "cond": {"$ne": ["$$this.run_id", run_id]}}},
                ]}, "sortBy": {"enqueued_at": 1, "run_id": 1}}},
                "active": None,
                "probes": {"$add": [{"$ifNull": ["$probes", 0]}, 1]},
            }}],
        )
        if moved.modified_count == 0:
            await self.enqueue(key, run_id, step_id or "", since)

    async def enqueue(self, key: str, run_id: str, step_id: str, since: dt.datetime | None = None) -> None:
        now = _now()
        entry = {"$literal": _entry(run_id, step_id, since or now)}
        queue = {"$ifNull": ["$queue", []]}
        # One atomic upsert (see lock); appended only when the run is neither
        # queued nor active yet.
        await self._col.update_one(
            {"_id": key},
            [{"$set": {**_defaults(now), "queue": {"$cond": [
                {"$or": [
                    {"$in": [run_id, {"$map": {"input": queue, "in": "$$this.run_id"}}]},
                    {"$eq": [{"$ifNull": ["$active.run_id", None]}, run_id]},
                ]},
                queue,
                # At its place: by when it first waited (stable, so ties keep arrival order).
                {"$sortArray": {"input": {"$concatArrays": [queue, [entry]]}, "sortBy": {"enqueued_at": 1, "run_id": 1}}},
            ]}}}],
            upsert=True,
        )

    async def requeue_front(self, key: str, run_id: str, step_id: str, enqueued_at=None) -> None:
        now = _now()
        await self._col.update_one(
            {"_id": key},
            [{"$set": {
                **_defaults(now),
                "active": {"$cond": [{"$eq": [{"$ifNull": ["$active.run_id", None]}, run_id]}, None,
                                     {"$ifNull": ["$active", None]}]},
                "queue": {"$sortArray": {"input": {"$concatArrays": [
                    [{"$literal": _entry(run_id, step_id, enqueued_at or now)}],
                    {"$filter": {"input": {"$ifNull": ["$queue", []]}, "cond": {"$ne": ["$$this.run_id", run_id]}}},
                ]}, "sortBy": {"enqueued_at": 1, "run_id": 1}}},
            }}],
            upsert=True,
        )

    async def claim_next(self, key: str, now: dt.datetime) -> QuotaQueueEntry | None:
        doc = await self._col.find_one_and_update(
            {
                "_id": key, "active": None, "queue.0": {"$exists": True},
                "$or": [{"locked_until": None}, {"locked_until": {"$lte": now}}],
            },
            [{"$set": {
                "active": {"$first": "$queue"},
                "queue": {"$slice": ["$queue", 1, {"$max": [1, {"$size": "$queue"}]}]},
                "updated_at": now,
            }}],
            projection={"active": 1},
            return_document=True,
        )
        if not doc or not doc.get("active"):
            return None
        return QuotaQueueEntry(**doc["active"])

    async def claim_all(self, key: str, now: dt.datetime) -> list[QuotaQueueEntry]:
        doc = await self._col.find_one_and_update(
            {
                "_id": key, "active": None, "queue.0": {"$exists": True},
                "$and": [
                    {"$or": [{"locked_until": None}, {"locked_until": {"$lte": now}}]},
                    # Known to be back: checked in the same update as the take.
                    {"$or": [{"confirmed": True}, {"resets_at": {"$ne": None}}]},
                ],
            },
            {"$set": {"queue": [], "updated_at": now}},
            projection={"queue": 1},
            return_document=False,  # the queue as it was
        )
        return [QuotaQueueEntry(**e) for e in (doc or {}).get("queue") or []]

    async def release(self, key: str, run_id: str, *, answered: bool = True) -> None:
        now = _now()
        if not answered:
            # The probe failed for another reason: not known whether the quota
            # is back, so the next one probes.
            await self.clear_active(key, run_id)
            await self.delete_if_idle(key, now)
            return
        await self._col.update_one(
            {"_id": key, "active.run_id": run_id},
            [{"$set": {
                "active": None, "probes": 0, "updated_at": now,
                # A lock set after it was claimed (another run hit the limit) stays.
                "locked_until": {"$cond": [{"$gt": ["$locked_until", now]}, "$locked_until", None]},
                # Otherwise the probe went through: the quota is back.
                "confirmed": {"$cond": [{"$gt": ["$locked_until", now]}, {"$ifNull": ["$confirmed", False]}, True]},
            }}],
        )
        await self.delete_if_idle(key, now)

    async def clear_active(self, key: str, run_id: str) -> None:
        await self._col.update_one({"_id": key, "active.run_id": run_id}, {"$set": {"active": None}})

    async def remove(self, key: str, run_id: str) -> None:
        await self._col.update_one({"_id": key}, {"$pull": {"queue": {"run_id": run_id}}})

    async def unlock(self, key: str, now: dt.datetime) -> bool:
        result = await self._col.update_one(
            {"_id": key}, {"$set": {"locked_until": now, "confirmed": True, "updated_at": now}},
        )
        return result.matched_count == 1

    async def delete_if_idle(self, key: str, now: dt.datetime) -> None:
        await self._col.delete_one({
            "_id": key, "active": None, "queue": {"$size": 0},
            "$or": [{"locked_until": None}, {"locked_until": {"$lte": now}}],
        })
