"""Storage for instance generations (MongoDB, plus an in-memory twin for tests).

One document per carrier service in ``carrier_instances``, keyed by the
Cloud Run service name (``K_SERVICE``, or ``INSTANCE_TAKEOVER_KEY``), so two
carrier services sharing a database never displace each other::

    {_id: "carrier", generation: 12,
     holder: {instance_id, revision, host, started_at},
     live: {"g11": {instance_id, revision, heartbeat_at}, "g12": {...}},
     claims: [<claim time>, ...]}   # the last CLAIM_HISTORY claims (churn breaker)

``generation`` only ever grows (``$inc``), so two processes claiming at once
get two different numbers and the higher one wins. ``live`` holds the
generations that have not handed over yet; a process removes its own entry
when it yields or shuts down.
"""

from __future__ import annotations

import copy
from abc import ABC, abstractmethod
from datetime import datetime
from typing import Any

from app.domain.models.instance_generation import (
    ClaimResult,
    GenerationState,
    InstanceIdentity,
    LiveGeneration,
)

COLLECTION = "carrier_instances"
DOC_ID = "carrier"
# How many claim times the document keeps for the churn breaker.
CLAIM_HISTORY = 20


def _live_key(generation: int) -> str:
    return f"g{int(generation)}"


def _state_from(doc: dict[str, Any] | None) -> GenerationState:
    if not doc:
        return GenerationState()
    live: list[LiveGeneration] = []
    for key, entry in (doc.get("live") or {}).items():
        if not (isinstance(key, str) and key.startswith("g") and key[1:].isdigit() and isinstance(entry, dict)):
            continue
        live.append(LiveGeneration(
            generation=int(key[1:]),
            instance_id=str(entry.get("instance_id") or ""),
            revision=str(entry.get("revision") or ""),
            heartbeat_at=entry["heartbeat_at"],
        ))
    live.sort(key=lambda entry: entry.generation)
    holder = doc.get("holder")
    claims = [t for t in (doc.get("claims") or []) if isinstance(t, datetime)]
    return GenerationState(
        generation=int(doc.get("generation") or 0),
        holder=InstanceIdentity.model_validate(holder) if isinstance(holder, dict) else None,
        live=live,
        claims=claims,
    )


def _live_entry(identity: InstanceIdentity, now: datetime) -> dict[str, Any]:
    return {"instance_id": identity.instance_id, "revision": identity.revision, "heartbeat_at": now}


def _claim_update(now: datetime) -> dict[str, Any]:
    return {"$inc": {"generation": 1}, "$push": {"claims": {"$each": [now], "$slice": -CLAIM_HISTORY}}}


class InstanceGenerationBackend(ABC):
    @abstractmethod
    async def read(self) -> GenerationState: ...

    @abstractmethod
    async def claim(self, identity: InstanceIdentity, now: datetime) -> ClaimResult:
        """Take the next generation for *identity* and register it as live."""

    @abstractmethod
    async def heartbeat(self, generation: int, identity: InstanceIdentity, now: datetime) -> bool:
        """Refresh *generation*'s live entry; whether it is still registered.

        The newest generation re-registers when its entry was pruned (a long
        pause made it look dead); an older one only refreshes an entry it has.
        """

    @abstractmethod
    async def release(self, generations: list[int]) -> None:
        """Drop generations from ``live``: handed over, shut down, or found dead."""

    async def close(self) -> None:  # noqa: B027 - optional hook
        pass


class MongoInstanceGenerationBackend(InstanceGenerationBackend):
    def __init__(self, uri: str, database: str, collection: str = COLLECTION, doc_id: str = DOC_ID) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._client = AsyncIOMotorClient(uri, tz_aware=True)
        self._col = self._client[database][collection]
        self.doc_id = doc_id or DOC_ID

    async def read(self) -> GenerationState:
        return _state_from(await self._col.find_one({"_id": self.doc_id}))

    async def claim(self, identity: InstanceIdentity, now: datetime) -> ClaimResult:
        from pymongo import ReturnDocument
        from pymongo.errors import DuplicateKeyError

        try:
            before = await self._col.find_one_and_update(
                {"_id": self.doc_id}, _claim_update(now),
                upsert=True, return_document=ReturnDocument.BEFORE,
            )
        except DuplicateKeyError:
            # Two first claims raced on the upsert: the document exists now.
            before = await self._col.find_one_and_update(
                {"_id": self.doc_id}, _claim_update(now), return_document=ReturnDocument.BEFORE,
            )
        previous = _state_from(before)
        generation = previous.generation + 1
        await self._col.update_one(
            {"_id": self.doc_id}, {"$set": {f"live.{_live_key(generation)}": _live_entry(identity, now)}},
        )
        # The holder only while nobody claimed after us.
        await self._col.update_one(
            {"_id": self.doc_id, "generation": generation}, {"$set": {"holder": identity.model_dump()}},
        )
        return ClaimResult(generation=generation, previous=previous)

    async def heartbeat(self, generation: int, identity: InstanceIdentity, now: datetime) -> bool:
        key = f"live.{_live_key(generation)}"
        res = await self._col.update_one(
            {"_id": self.doc_id, "$or": [{"generation": generation}, {key: {"$exists": True}}]},
            {"$set": {key: _live_entry(identity, now)}},
        )
        return res.matched_count == 1

    async def release(self, generations: list[int]) -> None:
        if not generations:
            return
        await self._col.update_one(
            {"_id": self.doc_id}, {"$unset": {f"live.{_live_key(g)}": "" for g in generations}},
        )

    async def close(self) -> None:
        self._client.close()


class InMemoryInstanceGenerationBackend(InstanceGenerationBackend):
    """Shared by several ``InstanceTakeover``s in tests, like one Mongo document."""

    def __init__(self, doc_id: str = DOC_ID) -> None:
        self.doc: dict[str, Any] | None = None
        self.doc_id = doc_id

    async def read(self) -> GenerationState:
        return _state_from(copy.deepcopy(self.doc))

    async def claim(self, identity: InstanceIdentity, now: datetime) -> ClaimResult:
        previous = _state_from(copy.deepcopy(self.doc))
        doc = self.doc if self.doc is not None else {"_id": self.doc_id}
        generation = int(doc.get("generation") or 0) + 1
        doc["generation"] = generation
        doc["claims"] = [*(doc.get("claims") or []), now][-CLAIM_HISTORY:]
        doc.setdefault("live", {})[_live_key(generation)] = _live_entry(identity, now)
        doc["holder"] = identity.model_dump()
        self.doc = doc
        return ClaimResult(generation=generation, previous=previous)

    async def heartbeat(self, generation: int, identity: InstanceIdentity, now: datetime) -> bool:
        if self.doc is None:
            return False
        live = self.doc.setdefault("live", {})
        if int(self.doc.get("generation") or 0) != generation and _live_key(generation) not in live:
            return False
        live[_live_key(generation)] = _live_entry(identity, now)
        return True

    async def release(self, generations: list[int]) -> None:
        live = (self.doc or {}).get("live") or {}
        for g in generations:
            live.pop(_live_key(g), None)
