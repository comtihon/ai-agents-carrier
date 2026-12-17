"""Storage of distributed schedules (MongoDB, plus an in-memory twin for tests).

One document per schedule (app.domain.models.schedule.Schedule) in the
``schedules`` collection. Every state change of a fire is a single-document
compare-and-set, so it is atomic across carrier replicas:

* ``claim_fire``: ``next_fire_at`` still holds the value the claimer read and no
  fire is in flight → ``next_fire_at`` moves on and ``inflight`` names the
  claimer. Two replicas reading the same due schedule: one wins.
* ``reclaim_stale``: the in-flight claim ran out (its replica died mid-fire) →
  another replica takes the *same* fire over; handlers make a refire
  idempotent (cron runs: the unique ``trigger_message_id``).
* ``finish_fire``: only the claim's owner clears it.
"""

from __future__ import annotations

import asyncio
import copy
from abc import ABC, abstractmethod
from datetime import datetime, timezone
from typing import Any

from app.domain.models.schedule import Schedule, ScheduleClaim, ScheduleSpec

_COLLECTION = "schedules"

# Fields the spec owns: an upsert of the spec writes these and nothing else.
_SPEC_FIELDS = (
    "kind", "handler", "cron", "timezone", "interval_s", "source", "workflow_id", "step_id",
    "payload", "enabled", "misfire", "misfire_grace_s", "max_pending",
)


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


def _aware(value: datetime | None) -> datetime | None:
    if value is not None and value.tzinfo is None:
        return value.replace(tzinfo=timezone.utc)
    return value


class ScheduleBackend(ABC):
    @abstractmethod
    async def ensure_indexes(self) -> None: ...

    @abstractmethod
    async def get(self, schedule_id: str) -> Schedule | None: ...

    @abstractmethod
    async def list(self, *, workflow_id: str | None = None, source: str | None = None) -> list[Schedule]: ...

    @abstractmethod
    async def insert(self, spec: ScheduleSpec, next_fire_at: datetime | None, now: datetime) -> bool:
        """Create the schedule; False when it exists already."""

    @abstractmethod
    async def update_spec(
        self,
        spec: ScheduleSpec,
        now: datetime,
        *,
        reschedule_to: datetime | None = None,
        expect_timing_hash: str | None = None,
        expect_enabled: bool | None = None,
    ) -> bool:
        """Write the spec fields of an existing schedule.

        With *reschedule_to*, ``next_fire_at`` moves there too, but only if the
        stored timing hash and enabled flag are still the expected ones (so two
        replicas saving the same change do not both reschedule).
        """

    @abstractmethod
    async def delete(self, schedule_id: str) -> None: ...

    @abstractmethod
    async def delete_workflow_schedules(self, workflow_id: str, keep_ids: set[str]) -> int:
        """Remove ``source=workflow`` schedules of *workflow_id* not in *keep_ids*."""

    @abstractmethod
    async def prune_workflow_schedules(self, keep_workflow_ids: set[str]) -> int:
        """Remove ``source=workflow`` schedules of workflows not in *keep_workflow_ids*."""

    @abstractmethod
    async def list_due(self, now: datetime, handlers: list[str], limit: int) -> list[Schedule]:
        """Enabled schedules of *handlers* with a fire due, or a claim that ran out."""

    @abstractmethod
    async def claim_fire(
        self, schedule_id: str, expected_next: datetime, new_next: datetime | None,
        claim: ScheduleClaim | None, now: datetime, result: str | None = None,
    ) -> bool:
        """Move ``next_fire_at`` from *expected_next* to *new_next*, claiming the fire.

        ``claim=None`` moves on without firing (a skipped misfire, recorded
        as *result*). False: another replica moved it first.
        """

    @abstractmethod
    async def reclaim_stale(self, schedule_id: str, stale: ScheduleClaim, owner_id: str, until: datetime) -> ScheduleClaim | None:
        """Take over a fire whose claim ran out; the new claim, or None."""

    @abstractmethod
    async def renew_claim(self, schedule_id: str, owner_id: str, fire_at: datetime, until: datetime) -> bool: ...

    @abstractmethod
    async def finish_fire(
        self, schedule_id: str, owner_id: str, fire_at: datetime, result: str, error: str | None, now: datetime,
    ) -> bool: ...

    @abstractmethod
    async def save_state(self, schedule_id: str, owner_id: str, fire_at: datetime, state: dict[str, Any]) -> bool:
        """Store handler state, only while *owner_id* holds the fire at *fire_at*."""

    @abstractmethod
    async def fire_soon(self, handler: str, now: datetime, state_match: dict[str, Any] | None = None) -> int:
        """Bring the next fire of *handler*'s idle, enabled schedules forward to *now*.

        Only schedules whose ``state`` holds every key/value of *state_match*;
        a fire in flight or already due is left alone. How many moved.
        """

    async def close(self) -> None:
        return None


def _to_doc(schedule: Schedule) -> dict[str, Any]:
    doc = schedule.model_dump(mode="python", by_alias=True)
    doc["_id"] = doc.pop("id")
    return doc


def _from_doc(doc: dict[str, Any]) -> Schedule:
    data = dict(doc)
    data["id"] = data.pop("_id")
    for key in ("next_fire_at", "last_fire_at", "created_at", "updated_at"):
        data[key] = _aware(data.get(key))
    if isinstance(data.get("inflight"), dict):
        inflight = dict(data["inflight"])
        inflight["fire_at"] = _aware(inflight.get("fire_at"))
        inflight["until"] = _aware(inflight.get("until"))
        data["inflight"] = inflight
    return Schedule.model_validate(data)


def _new_schedule(spec: ScheduleSpec, next_fire_at: datetime | None, now: datetime) -> Schedule:
    return Schedule(
        **spec.model_dump(), timing_hash=spec.timing_hash(), next_fire_at=next_fire_at,
        created_at=now, updated_at=now,
    )


class MongoScheduleBackend(ScheduleBackend):
    def __init__(self, uri: str, database: str, collection: str = _COLLECTION) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._client = AsyncIOMotorClient(uri, tz_aware=True)
        self._col = self._client[database][collection]

    async def ensure_indexes(self) -> None:
        await self._col.create_index([("enabled", 1), ("next_fire_at", 1)], name="due")
        await self._col.create_index([("inflight.until", 1)], name="inflight_until", sparse=True)
        await self._col.create_index([("workflow_id", 1)], name="workflow")

    async def get(self, schedule_id: str) -> Schedule | None:
        doc = await self._col.find_one({"_id": schedule_id})
        return _from_doc(doc) if doc else None

    async def list(self, *, workflow_id: str | None = None, source: str | None = None) -> list[Schedule]:
        query: dict[str, Any] = {}
        if workflow_id is not None:
            query["workflow_id"] = workflow_id
        if source is not None:
            query["source"] = source
        return [_from_doc(d) for d in await self._col.find(query).to_list(length=None)]

    async def insert(self, spec: ScheduleSpec, next_fire_at: datetime | None, now: datetime) -> bool:
        from pymongo.errors import DuplicateKeyError

        try:
            await self._col.insert_one(_to_doc(_new_schedule(spec, next_fire_at, now)))
            return True
        except DuplicateKeyError:
            return False

    async def update_spec(
        self, spec: ScheduleSpec, now: datetime, *, reschedule_to: datetime | None = None,
        expect_timing_hash: str | None = None, expect_enabled: bool | None = None,
    ) -> bool:
        fields = {k: v for k, v in spec.model_dump().items() if k in _SPEC_FIELDS}
        fields["updated_at"] = now
        query: dict[str, Any] = {"_id": spec.id}
        if reschedule_to is not None:
            fields["next_fire_at"] = reschedule_to
            fields["timing_hash"] = spec.timing_hash()
            if expect_timing_hash is not None:
                query["timing_hash"] = expect_timing_hash
            if expect_enabled is not None:
                query["enabled"] = expect_enabled
        result = await self._col.update_one(query, {"$set": fields})
        return result.matched_count == 1

    async def delete(self, schedule_id: str) -> None:
        await self._col.delete_one({"_id": schedule_id})

    async def delete_workflow_schedules(self, workflow_id: str, keep_ids: set[str]) -> int:
        result = await self._col.delete_many(
            {"source": "workflow", "workflow_id": workflow_id, "_id": {"$nin": sorted(keep_ids)}},
        )
        return result.deleted_count

    async def prune_workflow_schedules(self, keep_workflow_ids: set[str]) -> int:
        result = await self._col.delete_many(
            {"source": "workflow", "workflow_id": {"$nin": sorted(keep_workflow_ids)}},
        )
        return result.deleted_count

    async def list_due(self, now: datetime, handlers: list[str], limit: int) -> list[Schedule]:
        cursor = self._col.find({
            "enabled": True,
            "handler": {"$in": handlers},
            "$or": [
                {"inflight": None, "next_fire_at": {"$lte": now}},
                {"inflight.until": {"$lt": now}},
            ],
        }).sort("next_fire_at", 1).limit(limit)
        return [_from_doc(d) for d in await cursor.to_list(length=None)]

    async def claim_fire(
        self, schedule_id: str, expected_next: datetime, new_next: datetime | None,
        claim: ScheduleClaim | None, now: datetime, result: str | None = None,
    ) -> bool:
        fields: dict[str, Any] = {"next_fire_at": new_next, "updated_at": now}
        if claim is not None:
            fields["inflight"] = claim.model_dump()
        else:
            fields["last_result"] = result
        res = await self._col.update_one(
            {"_id": schedule_id, "enabled": True, "inflight": None, "next_fire_at": expected_next},
            {"$set": fields},
        )
        return res.matched_count == 1

    async def reclaim_stale(self, schedule_id: str, stale: ScheduleClaim, owner_id: str, until: datetime) -> ScheduleClaim | None:
        claim = ScheduleClaim(fire_at=stale.fire_at, owner_id=owner_id, until=until, attempt=stale.attempt + 1)
        res = await self._col.update_one(
            {
                "_id": schedule_id,
                "inflight.owner_id": stale.owner_id,
                "inflight.fire_at": stale.fire_at,
                "inflight.until": {"$lt": _utcnow()},
            },
            {"$set": {"inflight": claim.model_dump()}},
        )
        return claim if res.matched_count == 1 else None

    async def renew_claim(self, schedule_id: str, owner_id: str, fire_at: datetime, until: datetime) -> bool:
        res = await self._col.update_one(
            {"_id": schedule_id, "inflight.owner_id": owner_id, "inflight.fire_at": fire_at},
            {"$set": {"inflight.until": until}},
        )
        return res.matched_count == 1

    async def finish_fire(
        self, schedule_id: str, owner_id: str, fire_at: datetime, result: str, error: str | None, now: datetime,
    ) -> bool:
        res = await self._col.update_one(
            {"_id": schedule_id, "inflight.owner_id": owner_id, "inflight.fire_at": fire_at},
            {"$set": {
                "inflight": None, "last_fire_at": fire_at, "last_fired_by": owner_id,
                "last_result": result, "last_error": error, "updated_at": now,
            }},
        )
        return res.matched_count == 1

    async def save_state(self, schedule_id: str, owner_id: str, fire_at: datetime, state: dict[str, Any]) -> bool:
        res = await self._col.update_one(
            {"_id": schedule_id, "inflight.owner_id": owner_id, "inflight.fire_at": fire_at},
            {"$set": {"state": state}},
        )
        return res.matched_count == 1

    async def fire_soon(self, handler: str, now: datetime, state_match: dict[str, Any] | None = None) -> int:
        query: dict[str, Any] = {"handler": handler, "enabled": True, "inflight": None, "next_fire_at": {"$gt": now}}
        for key, value in (state_match or {}).items():
            query[f"state.{key}"] = value
        res = await self._col.update_many(query, {"$set": {"next_fire_at": now, "updated_at": now}})
        return res.modified_count

    async def close(self) -> None:
        self._client.close()


class InMemoryScheduleBackend(ScheduleBackend):
    """Process-local twin: one replica only (tests, deployments without Mongo schedules)."""

    def __init__(self) -> None:
        self._docs: dict[str, Schedule] = {}
        self._lock = asyncio.Lock()

    async def ensure_indexes(self) -> None:
        return None

    async def get(self, schedule_id: str) -> Schedule | None:
        doc = self._docs.get(schedule_id)
        return copy.deepcopy(doc) if doc else None

    async def list(self, *, workflow_id: str | None = None, source: str | None = None) -> list[Schedule]:
        return [
            copy.deepcopy(s) for s in self._docs.values()
            if (workflow_id is None or s.workflow_id == workflow_id) and (source is None or s.source == source)
        ]

    async def insert(self, spec: ScheduleSpec, next_fire_at: datetime | None, now: datetime) -> bool:
        async with self._lock:
            if spec.id in self._docs:
                return False
            self._docs[spec.id] = _new_schedule(spec, next_fire_at, now)
            return True

    async def update_spec(
        self, spec: ScheduleSpec, now: datetime, *, reschedule_to: datetime | None = None,
        expect_timing_hash: str | None = None, expect_enabled: bool | None = None,
    ) -> bool:
        async with self._lock:
            doc = self._docs.get(spec.id)
            if doc is None:
                return False
            if reschedule_to is not None:
                if expect_timing_hash is not None and doc.timing_hash_ != expect_timing_hash:
                    return False
                if expect_enabled is not None and doc.enabled != expect_enabled:
                    return False
            for key in _SPEC_FIELDS:
                setattr(doc, key, copy.deepcopy(getattr(spec, key)))
            doc.updated_at = now
            if reschedule_to is not None:
                doc.next_fire_at = reschedule_to
                doc.timing_hash_ = spec.timing_hash()
            return True

    async def delete(self, schedule_id: str) -> None:
        self._docs.pop(schedule_id, None)

    async def delete_workflow_schedules(self, workflow_id: str, keep_ids: set[str]) -> int:
        doomed = [
            k for k, s in self._docs.items()
            if s.source == "workflow" and s.workflow_id == workflow_id and k not in keep_ids
        ]
        for k in doomed:
            del self._docs[k]
        return len(doomed)

    async def prune_workflow_schedules(self, keep_workflow_ids: set[str]) -> int:
        doomed = [k for k, s in self._docs.items() if s.source == "workflow" and s.workflow_id not in keep_workflow_ids]
        for k in doomed:
            del self._docs[k]
        return len(doomed)

    async def list_due(self, now: datetime, handlers: list[str], limit: int) -> list[Schedule]:
        due = [
            s for s in self._docs.values()
            if s.enabled and s.handler in handlers and (
                (s.inflight is None and s.next_fire_at is not None and s.next_fire_at <= now)
                or (s.inflight is not None and s.inflight.until < now)
            )
        ]
        due.sort(key=lambda s: s.next_fire_at or now)
        return [copy.deepcopy(s) for s in due[:limit]]

    async def claim_fire(
        self, schedule_id: str, expected_next: datetime, new_next: datetime | None,
        claim: ScheduleClaim | None, now: datetime, result: str | None = None,
    ) -> bool:
        async with self._lock:
            doc = self._docs.get(schedule_id)
            if doc is None or not doc.enabled or doc.inflight is not None or doc.next_fire_at != expected_next:
                return False
            doc.next_fire_at = new_next
            doc.updated_at = now
            if claim is not None:
                doc.inflight = claim.model_copy()
            else:
                doc.last_result = result
            return True

    async def reclaim_stale(self, schedule_id: str, stale: ScheduleClaim, owner_id: str, until: datetime) -> ScheduleClaim | None:
        async with self._lock:
            doc = self._docs.get(schedule_id)
            cur = doc.inflight if doc else None
            if cur is None or cur.owner_id != stale.owner_id or cur.fire_at != stale.fire_at or cur.until >= _utcnow():
                return None
            doc.inflight = ScheduleClaim(fire_at=cur.fire_at, owner_id=owner_id, until=until, attempt=cur.attempt + 1)  # type: ignore[union-attr]
            return doc.inflight.model_copy()  # type: ignore[union-attr]

    async def renew_claim(self, schedule_id: str, owner_id: str, fire_at: datetime, until: datetime) -> bool:
        doc = self._docs.get(schedule_id)
        if doc is None or doc.inflight is None or doc.inflight.owner_id != owner_id or doc.inflight.fire_at != fire_at:
            return False
        doc.inflight.until = until
        return True

    async def finish_fire(
        self, schedule_id: str, owner_id: str, fire_at: datetime, result: str, error: str | None, now: datetime,
    ) -> bool:
        async with self._lock:
            doc = self._docs.get(schedule_id)
            if doc is None or doc.inflight is None or doc.inflight.owner_id != owner_id or doc.inflight.fire_at != fire_at:
                return False
            doc.inflight = None
            doc.last_fire_at = fire_at
            doc.last_fired_by = owner_id
            doc.last_result = result
            doc.last_error = error
            doc.updated_at = now
            return True

    async def save_state(self, schedule_id: str, owner_id: str, fire_at: datetime, state: dict[str, Any]) -> bool:
        doc = self._docs.get(schedule_id)
        if doc is None or doc.inflight is None or doc.inflight.owner_id != owner_id or doc.inflight.fire_at != fire_at:
            return False
        doc.state = copy.deepcopy(state)
        return True

    async def fire_soon(self, handler: str, now: datetime, state_match: dict[str, Any] | None = None) -> int:
        moved = 0
        async with self._lock:
            for doc in self._docs.values():
                if (
                    doc.handler == handler and doc.enabled and doc.inflight is None
                    and doc.next_fire_at is not None and doc.next_fire_at > now
                    and all(doc.state.get(k) == v for k, v in (state_match or {}).items())
                ):
                    doc.next_fire_at = now
                    doc.updated_at = now
                    moved += 1
        return moved
