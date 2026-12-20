"""Persistence of the trigger reconciler (``trigger_reconcile`` collection).

Item documents (``_id``: the item key, see :class:`~app.domain.models.reconcile.ReconcileItem`)
and one status document per source (``_id: "status:<source>"``).

Every write is a single-document atomic update, so replicas (and a webhook
racing the reconciler) never lose a count; :meth:`ReconcileStore.mark_gave_up`
answers ``True`` only to the caller that flipped the flag, which is what
makes the "gave up" comment one comment.
"""
from __future__ import annotations

import copy
import datetime as dt
from abc import ABC, abstractmethod
from typing import Any

from app.domain.models.reconcile import ReconcileItem, ReconcileStatus

COLLECTION = "trigger_reconcile"
_STATUS_PREFIX = "status:"


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


class ReconcileStore(ABC):
    async def ensure_indexes(self) -> None:  # noqa: B027 - optional hook
        return None

    @abstractmethod
    async def get(self, key: str) -> ReconcileItem | None: ...

    @abstractmethod
    async def record_start(
        self, key: str, *, source: str, workflow_id: str, target: dict[str, Any], version: str,
        run_id: str, by: str,
    ) -> None:
        """A run was started for *key*. ``by="event"`` (a real event) resets the
        attempts and the "gave up" flag; ``by="reconciler"`` counts one attempt."""

    @abstractmethod
    async def reset(self, key: str, version: str, *, keep_run: bool = False) -> None:
        """Start counting afresh (a new commit, a successful run)."""

    @abstractmethod
    async def mark_gave_up(self, key: str, error: str | None) -> bool:
        """Flag *key* as given up; ``True`` only for the call that set the flag."""

    @abstractmethod
    async def list_gave_up(self, limit: int = 50) -> list[ReconcileItem]: ...

    @abstractmethod
    async def get_status(self, source: str) -> ReconcileStatus: ...

    @abstractmethod
    async def save_status(self, status: ReconcileStatus, *, started: int, given_up: int) -> None:
        """Store the last pass and add its counts to the totals."""


def _start_update(source: str, workflow_id: str, target: dict[str, Any], version: str, run_id: str,
                  by: str) -> tuple[dict[str, Any], dict[str, Any]]:
    now = _now()
    fields = {
        "source": source, "workflow_id": workflow_id, "target": target, "version": version,
        "last_run_id": run_id, "last_started_by": by, "last_started_at": now, "updated_at": now,
    }
    if by == "event":
        fields.update(attempts=0, gave_up=False, gave_up_at=None, last_error=None)
        return fields, {}
    return fields, {"attempts": 1}


class InMemoryReconcileStore(ReconcileStore):
    """Process-local store (tests, local runs without Mongo)."""

    def __init__(self) -> None:
        self.items: dict[str, dict[str, Any]] = {}
        self.status: dict[str, dict[str, Any]] = {}

    async def get(self, key: str) -> ReconcileItem | None:
        doc = self.items.get(key)
        return ReconcileItem(key=key, **copy.deepcopy(doc)) if doc else None

    async def record_start(self, key, *, source, workflow_id, target, version, run_id, by) -> None:
        fields, inc = _start_update(source, workflow_id, target, version, run_id, by)
        doc = self.items.setdefault(key, {"attempts": 0})
        doc.update(fields)
        for k, v in inc.items():
            doc[k] = int(doc.get(k) or 0) + v

    async def reset(self, key: str, version: str, *, keep_run: bool = False) -> None:
        doc = self.items.get(key)
        if doc is None:
            return
        doc.update(version=version, attempts=0, gave_up=False, gave_up_at=None, updated_at=_now())
        if not keep_run:
            doc.update(last_run_id=None, last_started_by=None, last_error=None)

    async def mark_gave_up(self, key: str, error: str | None) -> bool:
        doc = self.items.get(key)
        if doc is None or doc.get("gave_up"):
            return False
        doc.update(gave_up=True, gave_up_at=_now(), last_error=error, updated_at=_now())
        return True

    async def list_gave_up(self, limit: int = 50) -> list[ReconcileItem]:
        found = [ReconcileItem(key=k, **copy.deepcopy(d)) for k, d in self.items.items() if d.get("gave_up")]
        found.sort(key=lambda i: i.gave_up_at or _now(), reverse=True)
        return found[:limit]

    async def get_status(self, source: str) -> ReconcileStatus:
        doc = self.status.get(source)
        return ReconcileStatus(**copy.deepcopy(doc)) if doc else ReconcileStatus(source=source)  # type: ignore[arg-type]

    async def save_status(self, status: ReconcileStatus, *, started: int, given_up: int) -> None:
        prev = await self.get_status(status.source)
        data = status.model_dump()
        data["total_started"] = prev.total_started + started
        data["total_given_up"] = prev.total_given_up + given_up
        self.status[status.source] = data


class MongoReconcileStore(ReconcileStore):
    def __init__(self, uri: str, database: str, collection: str = COLLECTION) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][collection]

    async def ensure_indexes(self) -> None:
        await self._col.create_index(
            [("gave_up", 1), ("gave_up_at", -1)], name="gave_up",
            partialFilterExpression={"gave_up": True},
        )

    @staticmethod
    def _item(doc: dict[str, Any]) -> ReconcileItem:
        data = dict(doc)
        key = data.pop("_id")
        return ReconcileItem(key=key, **data)

    async def get(self, key: str) -> ReconcileItem | None:
        doc = await self._col.find_one({"_id": key})
        return self._item(doc) if doc else None

    async def record_start(self, key, *, source, workflow_id, target, version, run_id, by) -> None:
        fields, inc = _start_update(source, workflow_id, target, version, run_id, by)
        update: dict[str, Any] = {"$set": fields}
        if inc:
            update["$inc"] = inc
        await self._col.update_one({"_id": key}, update, upsert=True)

    async def reset(self, key: str, version: str, *, keep_run: bool = False) -> None:
        fields: dict[str, Any] = {"version": version, "attempts": 0, "gave_up": False, "gave_up_at": None,
                                  "updated_at": _now()}
        if not keep_run:
            fields.update(last_run_id=None, last_started_by=None, last_error=None)
        await self._col.update_one({"_id": key}, {"$set": fields})

    async def mark_gave_up(self, key: str, error: str | None) -> bool:
        now = _now()
        result = await self._col.update_one(
            {"_id": key, "gave_up": {"$ne": True}},
            {"$set": {"gave_up": True, "gave_up_at": now, "last_error": error, "updated_at": now}},
        )
        return result.modified_count == 1

    async def list_gave_up(self, limit: int = 50) -> list[ReconcileItem]:
        cursor = self._col.find({"gave_up": True}).sort("gave_up_at", -1).limit(int(limit))
        return [self._item(doc) for doc in await cursor.to_list(length=None)]

    async def get_status(self, source: str) -> ReconcileStatus:
        doc = await self._col.find_one({"_id": _STATUS_PREFIX + source})
        if not doc:
            return ReconcileStatus(source=source)  # type: ignore[arg-type]
        doc.pop("_id", None)
        return ReconcileStatus(**doc)

    async def save_status(self, status: ReconcileStatus, *, started: int, given_up: int) -> None:
        data = status.model_dump(exclude={"total_started", "total_given_up"})
        await self._col.update_one(
            {"_id": _STATUS_PREFIX + status.source},
            {"$set": data, "$inc": {"total_started": int(started), "total_given_up": int(given_up)}},
            upsert=True,
        )
