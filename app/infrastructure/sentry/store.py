"""Persistence for the Sentry integration: its UI-entered settings and the
per-issue deduplication claims of ``sentry_trigger`` steps.

Settings document (``integrations`` collection, ``_id: "sentry"``)::

    {url, org,
     auth_token:    {secret_enc: "kms1:..."} | {secret_ref: "<Secret Manager ref>"},
     client_secret: {secret_enc: "kms1:..."} | {secret_ref: "<Secret Manager ref>"},
     updated_by, updated_at}

No plaintext secret is ever written: :mod:`app.infrastructure.sentry.integration`
encrypts (or swaps for a reference) before calling :meth:`save`.
"""
from __future__ import annotations

import datetime as dt
from abc import ABC, abstractmethod
from typing import Any

from app.infrastructure.integration_settings import (  # noqa: E402 — re-exported
    InMemoryIntegrationSettingsStore as InMemorySentrySettingsStore,
    IntegrationSettingsStore as SentrySettingsStore,
    MongoIntegrationSettingsStore,
)

SETTINGS_ID = "sentry"


def MongoSentrySettingsStore(uri: str, database: str) -> MongoIntegrationSettingsStore:  # noqa: N802
    return MongoIntegrationSettingsStore(uri, database, SETTINGS_ID)


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def _aware(value: Any) -> Any:
    # Mongo hands datetimes back naive (UTC).
    if isinstance(value, dt.datetime) and value.tzinfo is None:
        return value.replace(tzinfo=dt.timezone.utc)
    return value



class SentryDedupStore(ABC):
    """One claim per (workflow, trigger step, Sentry issue) and window."""

    async def ensure_indexes(self) -> None:  # noqa: B027 — optional hook
        return None

    @abstractmethod
    async def claim(self, key: str, window_seconds: int) -> bool:
        """``True`` when nobody holds an unexpired claim on *key* (now we do)."""

    @abstractmethod
    async def release(self, key: str) -> None:
        """Drop a claim whose run could not be started."""

    @abstractmethod
    async def attach_run(self, key: str, run_id: str) -> None: ...


# ── in-memory (tests, local runs without Mongo) ──────────────────────────────



class InMemorySentryDedupStore(SentryDedupStore):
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


# ── MongoDB ──────────────────────────────────────────────────────────────────



class MongoSentryDedupStore(SentryDedupStore):
    """Claims as documents keyed by ``_id``; a TTL index sweeps expired ones.

    The TTL monitor runs about once a minute, so an expired claim may still be
    present: :meth:`claim` takes it over explicitly instead of waiting.
    """

    _COLLECTION = "sentry_trigger_dedup"

    def __init__(self, uri: str, database: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][self._COLLECTION]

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
