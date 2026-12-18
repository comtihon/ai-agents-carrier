"""Storage for definition repositories (docs/definition-repos.md).

One document per repository in ``definition_repos``. Secrets are stored only
protected (KMS ciphertext or a reference), as the service hands them over.
``claim_sync`` is a lease, so a sync runs on one replica at a time per repository.
"""

from __future__ import annotations

from abc import ABC, abstractmethod
from datetime import datetime, timedelta, timezone
from typing import Any

from app.domain.models.definition_repo import DefinitionRepo, RepoStatus, RunnerKey


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


def _doc(repo: DefinitionRepo) -> dict[str, Any]:
    doc = repo.model_dump(mode="python")
    doc["_id"] = doc.pop("id")
    return doc


def _repo(doc: dict[str, Any]) -> DefinitionRepo:
    doc = dict(doc)
    doc["id"] = doc.pop("_id")
    doc.pop("sync_lease_until", None)
    doc.pop("sync_lease_holder", None)
    doc.pop("webhook_at", None)
    return DefinitionRepo.model_validate(doc)


class DefinitionRepoBackend(ABC):
    @abstractmethod
    async def list(self) -> list[DefinitionRepo]: ...

    @abstractmethod
    async def get(self, repo_id: str) -> DefinitionRepo | None: ...

    @abstractmethod
    async def create(self, repo: DefinitionRepo) -> bool:
        """Insert; ``False`` when the id is taken."""

    @abstractmethod
    async def save(self, repo: DefinitionRepo) -> None:
        """Replace the settings (not the status)."""

    @abstractmethod
    async def set_status(self, repo_id: str, status: RepoStatus, runner_keys: list[RunnerKey] | None = None) -> None:
        """Store the sync status (and, when given, the pre-authorised runners)."""

    @abstractmethod
    async def delete(self, repo_id: str) -> None: ...

    @abstractmethod
    async def claim_sync(self, repo_id: str, holder: str, ttl_s: float) -> bool:
        """Take the repository's sync lease; ``False`` while another holds it."""

    @abstractmethod
    async def release_sync(self, repo_id: str, holder: str) -> None: ...

    @abstractmethod
    async def note_webhook(self, repo_id: str, min_interval_s: float) -> bool:
        """``True`` at most once per *min_interval_s* per repository."""


class MongoDefinitionRepoBackend(DefinitionRepoBackend):
    def __init__(self, uri: str, database: str) -> None:
        from motor.motor_asyncio import AsyncIOMotorClient

        self._client = AsyncIOMotorClient(uri, tz_aware=True)
        self._col = self._client[database]["definition_repos"]

    async def list(self) -> list[DefinitionRepo]:
        return [_repo(d) for d in await self._col.find({}).sort("_id", 1).to_list(None)]

    async def get(self, repo_id: str) -> DefinitionRepo | None:
        doc = await self._col.find_one({"_id": repo_id})
        return _repo(doc) if doc else None

    async def create(self, repo: DefinitionRepo) -> bool:
        from pymongo.errors import DuplicateKeyError

        try:
            await self._col.insert_one(_doc(repo))
        except DuplicateKeyError:
            return False
        return True

    async def save(self, repo: DefinitionRepo) -> None:
        doc = _doc(repo)
        doc.pop("_id")
        doc.pop("status")
        doc.pop("runner_keys")
        await self._col.update_one({"_id": repo.id}, {"$set": doc})

    async def set_status(self, repo_id: str, status: RepoStatus, runner_keys: list[RunnerKey] | None = None) -> None:
        fields: dict[str, Any] = {"status": status.model_dump(mode="python")}
        if runner_keys is not None:
            fields["runner_keys"] = [k.model_dump(mode="python") for k in runner_keys]
        await self._col.update_one({"_id": repo_id}, {"$set": fields})

    async def delete(self, repo_id: str) -> None:
        await self._col.delete_one({"_id": repo_id})

    async def claim_sync(self, repo_id: str, holder: str, ttl_s: float) -> bool:
        now = _utcnow()
        res = await self._col.update_one(
            {"_id": repo_id, "$or": [{"sync_lease_until": {"$exists": False}}, {"sync_lease_until": {"$lt": now}},
                                     {"sync_lease_holder": holder}]},
            {"$set": {"sync_lease_until": now + timedelta(seconds=ttl_s), "sync_lease_holder": holder}},
        )
        return res.modified_count == 1

    async def release_sync(self, repo_id: str, holder: str) -> None:
        await self._col.update_one(
            {"_id": repo_id, "sync_lease_holder": holder},
            {"$unset": {"sync_lease_until": "", "sync_lease_holder": ""}},
        )

    async def note_webhook(self, repo_id: str, min_interval_s: float) -> bool:
        now = _utcnow()
        res = await self._col.update_one(
            {"_id": repo_id, "$or": [{"webhook_at": {"$exists": False}},
                                     {"webhook_at": {"$lt": now - timedelta(seconds=min_interval_s)}}]},
            {"$set": {"webhook_at": now}},
        )
        return res.modified_count == 1

    async def close(self) -> None:
        self._client.close()


class InMemoryDefinitionRepoBackend(DefinitionRepoBackend):
    def __init__(self) -> None:
        self.repos: dict[str, DefinitionRepo] = {}
        self.leases: dict[str, tuple[str, datetime]] = {}
        self.webhooks: dict[str, datetime] = {}

    async def list(self) -> list[DefinitionRepo]:
        return [r.model_copy(deep=True) for _, r in sorted(self.repos.items())]

    async def get(self, repo_id: str) -> DefinitionRepo | None:
        r = self.repos.get(repo_id)
        return r.model_copy(deep=True) if r else None

    async def create(self, repo: DefinitionRepo) -> bool:
        if repo.id in self.repos:
            return False
        self.repos[repo.id] = repo.model_copy(deep=True)
        return True

    async def save(self, repo: DefinitionRepo) -> None:
        if repo.id in self.repos:
            old = self.repos[repo.id]
            self.repos[repo.id] = repo.model_copy(deep=True, update={"status": old.status, "runner_keys": old.runner_keys})

    async def set_status(self, repo_id: str, status: RepoStatus, runner_keys: list[RunnerKey] | None = None) -> None:
        if repo_id in self.repos:
            self.repos[repo_id].status = status.model_copy(deep=True)
            if runner_keys is not None:
                self.repos[repo_id].runner_keys = [k.model_copy() for k in runner_keys]

    async def delete(self, repo_id: str) -> None:
        self.repos.pop(repo_id, None)

    async def claim_sync(self, repo_id: str, holder: str, ttl_s: float) -> bool:
        now = _utcnow()
        current = self.leases.get(repo_id)
        if current and current[0] != holder and current[1] > now:
            return False
        self.leases[repo_id] = (holder, now + timedelta(seconds=ttl_s))
        return True

    async def release_sync(self, repo_id: str, holder: str) -> None:
        if self.leases.get(repo_id, ("",))[0] == holder:
            self.leases.pop(repo_id, None)

    async def note_webhook(self, repo_id: str, min_interval_s: float) -> bool:
        now = _utcnow()
        last = self.webhooks.get(repo_id)
        if last and last > now - timedelta(seconds=min_interval_s):
            return False
        self.webhooks[repo_id] = now
        return True
