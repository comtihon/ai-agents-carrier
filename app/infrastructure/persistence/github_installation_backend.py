"""Installations of the GitHub App that carrier acts on.

``github_installations`` collection, ``_id``: the installation id. Written by
the setup callback and kept in sync by the ``installation*`` webhooks
(app.infrastructure.github.integration).
"""
from __future__ import annotations

import datetime as dt
from abc import ABC, abstractmethod
from typing import Any

from app.domain.models.github_installation import GitHubInstallation


def _now() -> dt.datetime:
    return dt.datetime.now(dt.timezone.utc)


def _aware(value: Any) -> Any:
    # Mongo hands datetimes back naive (UTC).
    if isinstance(value, dt.datetime) and value.tzinfo is None:
        return value.replace(tzinfo=dt.timezone.utc)
    return value


class InstallationStore(ABC):
    @abstractmethod
    async def list_all(self) -> list[GitHubInstallation]: ...

    @abstractmethod
    async def get(self, installation_id: int) -> GitHubInstallation | None: ...

    @abstractmethod
    async def upsert(self, installation_id: int, fields: dict[str, Any]) -> None:
        """Create or update; ``created_at`` is set once, ``updated_at`` always."""

    @abstractmethod
    async def delete(self, installation_id: int) -> bool: ...


class InMemoryInstallationStore(InstallationStore):
    def __init__(self) -> None:
        self.docs: dict[int, dict[str, Any]] = {}

    async def list_all(self) -> list[GitHubInstallation]:
        return [GitHubInstallation.model_validate(d) for _, d in sorted(self.docs.items())]

    async def get(self, installation_id: int) -> GitHubInstallation | None:
        doc = self.docs.get(int(installation_id))
        return GitHubInstallation.model_validate(doc) if doc else None

    async def upsert(self, installation_id: int, fields: dict[str, Any]) -> None:
        now = _now()
        doc = self.docs.setdefault(int(installation_id), {"installation_id": int(installation_id), "created_at": now})
        doc.update({k: v for k, v in fields.items() if k != "installation_id"})
        doc["updated_at"] = now

    async def delete(self, installation_id: int) -> bool:
        return self.docs.pop(int(installation_id), None) is not None


class MongoInstallationStore(InstallationStore):
    _COLLECTION = "github_installations"

    def __init__(self, uri: str, database: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._col = AsyncIOMotorClient(uri)[database][self._COLLECTION]

    @staticmethod
    def _model(doc: dict[str, Any]) -> GitHubInstallation:
        data = {k: _aware(v) for k, v in doc.items() if k != "_id"}
        return GitHubInstallation.model_validate({**data, "installation_id": int(doc["_id"])})

    async def list_all(self) -> list[GitHubInstallation]:
        return [self._model(d) async for d in self._col.find({}).sort("_id", 1)]

    async def get(self, installation_id: int) -> GitHubInstallation | None:
        doc = await self._col.find_one({"_id": int(installation_id)})
        return self._model(doc) if doc else None

    async def upsert(self, installation_id: int, fields: dict[str, Any]) -> None:
        now = _now()
        data = {k: v for k, v in fields.items() if k not in ("installation_id", "created_at", "updated_at")}
        await self._col.update_one(
            {"_id": int(installation_id)},
            {"$set": {**data, "updated_at": now}, "$setOnInsert": {"created_at": now}},
            upsert=True,
        )

    async def delete(self, installation_id: int) -> bool:
        result = await self._col.delete_one({"_id": int(installation_id)})
        return bool(result.deleted_count)
