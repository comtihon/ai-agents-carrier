"""Where ``gbrain_events`` triggers keep their place in gbrain's event outbox.

One document per (workflow, trigger step): the cursor after the last event
that started a run (or was a duplicate of one), when the trigger last
polled, and when gbrain last asked to be polled early (signed wake push).
gbrain keeps events for 7 days; the executor owns its cursor.
"""
from __future__ import annotations

import datetime as dt
from abc import ABC, abstractmethod
from typing import Any


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def _key(workflow_id: str, step_id: str) -> str:
    return f"{workflow_id}:{step_id}"


class GbrainTriggerStateStore(ABC):
    async def ensure_indexes(self) -> None:  # noqa: B027 - optional hook
        return None

    @abstractmethod
    async def get(self, workflow_id: str, step_id: str) -> dict[str, Any] | None:
        """``{cursor, brain_id, last_polled_at, wake_requested_at, initialized}``
        or ``None``. ``initialized`` false: still skipping to the outbox's end
        (a trigger that starts from the latest event)."""

    @abstractmethod
    async def save(
        self, workflow_id: str, step_id: str, *, brain_id: str, cursor: str | None, polled_at: dt.datetime,
        initialized: bool = True,
    ) -> None: ...

    @abstractmethod
    async def request_wake(self, brain_id: str, at: dt.datetime | None = None) -> int:
        """Mark every trigger on *brain_id* due now; how many there are."""

    @abstractmethod
    async def forget_workflow(self, workflow_id: str) -> None: ...


class InMemoryGbrainTriggerStateStore(GbrainTriggerStateStore):
    def __init__(self) -> None:
        self.docs: dict[str, dict[str, Any]] = {}

    async def get(self, workflow_id: str, step_id: str) -> dict[str, Any] | None:
        doc = self.docs.get(_key(workflow_id, step_id))
        return dict(doc) if doc else None

    async def save(
        self, workflow_id: str, step_id: str, *, brain_id: str, cursor: str | None, polled_at: dt.datetime,
        initialized: bool = True,
    ) -> None:
        doc = self.docs.setdefault(_key(workflow_id, step_id), {"workflow_id": workflow_id, "step_id": step_id})
        doc.update(brain_id=brain_id, cursor=cursor, last_polled_at=polled_at, initialized=initialized)

    async def request_wake(self, brain_id: str, at: dt.datetime | None = None) -> int:
        n = 0
        for doc in self.docs.values():
            if doc.get("brain_id") == brain_id:
                doc["wake_requested_at"] = at or _now()
                n += 1
        return n

    async def forget_workflow(self, workflow_id: str) -> None:
        for key in [k for k, d in self.docs.items() if d.get("workflow_id") == workflow_id]:
            self.docs.pop(key, None)


class MongoGbrainTriggerStateStore(GbrainTriggerStateStore):
    """Documents ``<workflow>:<step>`` of ``gbrain_event_cursors``."""

    COLLECTION = "gbrain_event_cursors"

    def __init__(self, uri: str, database: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][self.COLLECTION]

    async def ensure_indexes(self) -> None:
        await self._col.create_index("brain_id")
        await self._col.create_index("workflow_id")

    async def get(self, workflow_id: str, step_id: str) -> dict[str, Any] | None:
        doc = await self._col.find_one({"_id": _key(workflow_id, step_id)})
        if not doc:
            return None
        doc.pop("_id", None)
        return doc

    async def save(
        self, workflow_id: str, step_id: str, *, brain_id: str, cursor: str | None, polled_at: dt.datetime,
        initialized: bool = True,
    ) -> None:
        await self._col.update_one(
            {"_id": _key(workflow_id, step_id)},
            {"$set": {
                "workflow_id": workflow_id, "step_id": step_id, "brain_id": brain_id,
                "cursor": cursor, "last_polled_at": polled_at, "initialized": initialized,
            }},
            upsert=True,
        )

    async def request_wake(self, brain_id: str, at: dt.datetime | None = None) -> int:
        result = await self._col.update_many({"brain_id": brain_id}, {"$set": {"wake_requested_at": at or _now()}})
        return int(result.matched_count)

    async def forget_workflow(self, workflow_id: str) -> None:
        await self._col.delete_many({"workflow_id": workflow_id})
