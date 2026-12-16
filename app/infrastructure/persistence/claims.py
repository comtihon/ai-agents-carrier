"""Expiring claims: "has anybody done X within the last N seconds?".

Used for webhook deduplication: the ``sentry_trigger`` steps' one run per
issue and window, and the GitHub integration's delivery and per-rule claims.
A claim is held by whoever took it first until it expires; a caller that
could not finish its work gives the claim back (:meth:`ClaimStore.release`)
so the next delivery can try again.
"""
from __future__ import annotations

import datetime as dt
from abc import ABC, abstractmethod
from typing import Any


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


class ClaimStore(ABC):
    async def ensure_indexes(self) -> None:  # noqa: B027 - optional hook
        return None

    @abstractmethod
    async def claim(self, key: str, window_seconds: int) -> bool:
        """``True`` when nobody holds an unexpired claim on *key* (now we do)."""

    @abstractmethod
    async def release(self, key: str) -> None:
        """Drop a claim whose work could not be done."""

    @abstractmethod
    async def attach_run(self, key: str, run_id: str) -> None: ...


class InMemoryClaimStore(ClaimStore):
    """Process-local claims (tests, local runs without Mongo)."""

    def __init__(self) -> None:
        self.claims: dict[str, dict[str, Any]] = {}

    async def claim(self, key: str, window_seconds: int) -> bool:
        now = _now()
        held = self.claims.get(key)
        if held and held["expires_at"] > now:
            held["suppressed"] = held.get("suppressed", 0) + 1
            return False
        self.claims[key] = {"expires_at": now + dt.timedelta(seconds=window_seconds), "suppressed": 0}
        return True

    async def release(self, key: str) -> None:
        self.claims.pop(key, None)

    async def attach_run(self, key: str, run_id: str) -> None:
        if key in self.claims:
            self.claims[key]["run_id"] = run_id


class MongoClaimStore(ClaimStore):
    """Claims as documents keyed by ``_id``; a TTL index sweeps expired ones.

    The TTL monitor runs about once a minute, so an expired claim may still be
    present: :meth:`claim` takes it over explicitly instead of waiting.
    """

    def __init__(self, uri: str, database: str, collection: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][collection]

    async def ensure_indexes(self) -> None:
        await self._col.create_index("expires_at", expireAfterSeconds=0)

    async def claim(self, key: str, window_seconds: int) -> bool:
        from pymongo.errors import DuplicateKeyError

        now = _now()
        expires = now + dt.timedelta(seconds=window_seconds)
        try:
            await self._col.insert_one(
                {"_id": key, "created_at": now, "expires_at": expires, "suppressed": 0}
            )
            return True
        except DuplicateKeyError:
            pass
        taken = await self._col.update_one(
            {"_id": key, "expires_at": {"$lte": now}},
            {"$set": {"created_at": now, "expires_at": expires, "suppressed": 0}, "$unset": {"run_id": ""}},
        )
        if taken.modified_count:
            return True
        await self._col.update_one({"_id": key}, {"$inc": {"suppressed": 1}, "$set": {"last_suppressed_at": now}})
        return False

    async def release(self, key: str) -> None:
        await self._col.delete_one({"_id": key})

    async def attach_run(self, key: str, run_id: str) -> None:
        await self._col.update_one({"_id": key}, {"$set": {"run_id": run_id}})
