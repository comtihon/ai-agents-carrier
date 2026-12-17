"""Seed markers of integration workflow packs (docs/integration-packs.md).

One marker per (integration, brain scope): written the first time the
integration became active for that scope and its default workflows were
created. Seeding never runs twice for a scope, so an admin who deleted a
default workflow does not get it back on the next restart; "recreate default
workflows" does that on request.
"""
from __future__ import annotations

import datetime as dt
from abc import ABC, abstractmethod
from typing import Any


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def marker_id(integration: str, scope: str) -> str:
    return f"{integration}:{scope}"


class IntegrationPackMarkerStore(ABC):
    async def ensure_indexes(self) -> None:  # noqa: B027 - optional hook
        return None

    @abstractmethod
    async def claim_seed(self, integration: str, scope: str, pack_version: str) -> bool:
        """Record that *scope* is being seeded; ``False`` when it already was
        (by this or another replica)."""

    @abstractmethod
    async def get(self, integration: str, scope: str) -> dict[str, Any] | None: ...

    @abstractmethod
    async def record(self, integration: str, scope: str, *, pack_version: str, workflow_ids: list[str]) -> None:
        """Note what was seeded or recreated (keeps the original seed time)."""


class InMemoryIntegrationPackMarkerStore(IntegrationPackMarkerStore):
    def __init__(self) -> None:
        self.markers: dict[str, dict[str, Any]] = {}

    async def claim_seed(self, integration: str, scope: str, pack_version: str) -> bool:
        key = marker_id(integration, scope)
        if key in self.markers:
            return False
        self.markers[key] = {
            "integration": integration, "scope": scope, "pack_version": pack_version,
            "seeded_at": _now(), "workflow_ids": [],
        }
        return True

    async def get(self, integration: str, scope: str) -> dict[str, Any] | None:
        doc = self.markers.get(marker_id(integration, scope))
        return dict(doc) if doc else None

    async def record(self, integration: str, scope: str, *, pack_version: str, workflow_ids: list[str]) -> None:
        doc = self.markers.setdefault(
            marker_id(integration, scope), {"integration": integration, "scope": scope, "seeded_at": _now()},
        )
        doc.update(pack_version=pack_version, workflow_ids=list(workflow_ids), updated_at=_now())


class MongoIntegrationPackMarkerStore(IntegrationPackMarkerStore):
    """Documents ``<integration>:<scope>`` of ``integration_pack_markers``.

    The marker's ``_id`` is the uniqueness: the insert in :meth:`claim_seed`
    succeeds on exactly one replica.
    """

    COLLECTION = "integration_pack_markers"

    def __init__(self, uri: str, database: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][self.COLLECTION]

    async def ensure_indexes(self) -> None:
        await self._col.create_index("integration")

    async def claim_seed(self, integration: str, scope: str, pack_version: str) -> bool:
        from pymongo.errors import DuplicateKeyError

        try:
            await self._col.insert_one({
                "_id": marker_id(integration, scope), "integration": integration, "scope": scope,
                "pack_version": pack_version, "seeded_at": _now(), "workflow_ids": [],
            })
            return True
        except DuplicateKeyError:
            return False

    async def get(self, integration: str, scope: str) -> dict[str, Any] | None:
        doc = await self._col.find_one({"_id": marker_id(integration, scope)})
        if not doc:
            return None
        doc.pop("_id", None)
        return doc

    async def record(self, integration: str, scope: str, *, pack_version: str, workflow_ids: list[str]) -> None:
        await self._col.update_one(
            {"_id": marker_id(integration, scope)},
            {
                "$set": {"pack_version": pack_version, "workflow_ids": list(workflow_ids), "updated_at": _now()},
                "$setOnInsert": {"integration": integration, "scope": scope, "seeded_at": _now()},
            },
            upsert=True,
        )
