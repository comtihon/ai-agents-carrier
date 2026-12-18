"""MongoDefinitionRepoBackend against a real MongoDB: the settings/status split,
the sync lease and the webhook rate limit (docs/definition-repos.md)."""

from __future__ import annotations

import pytest

from app.domain.models.definition_repo import DefinitionRepo, RepoAuth, RepoStatus, RunnerKey
from app.infrastructure.persistence.definition_repo_backend import MongoDefinitionRepoBackend

_DB = "test_langgraph_integration"
_URI = "mongodb://localhost:27017"


@pytest.fixture
async def backend():
    b = MongoDefinitionRepoBackend(_URI, _DB)
    await b._col.delete_many({})
    yield b
    await b._col.delete_many({})
    await b.close()


async def test_settings_and_status_are_stored_apart(backend: MongoDefinitionRepoBackend) -> None:
    repo = DefinitionRepo(id="market", url="https://github.com/o/r.git",
                          auth=RepoAuth(kind="token", username="bot", token={"secret_enc": "kms1:abc"}))
    assert await backend.create(repo)
    assert not await backend.create(repo)  # id taken
    key = RunnerKey(name="dc1", thumbprint="t" * 43, runner_id="rnr-1", path="runners/dc1.yaml")
    await backend.set_status("market", RepoStatus(state="ok", commit="c" * 40), [key])
    # A settings save keeps the status and the runner keys the sync wrote.
    repo.name = "Market"
    await backend.save(repo)
    got = await backend.get("market")
    assert got.name == "Market" and got.status.commit == "c" * 40 and got.runner_keys[0].runner_id == "rnr-1"
    assert got.auth.token == {"secret_enc": "kms1:abc"}
    assert [r.id for r in await backend.list()] == ["market"]
    await backend.delete("market")
    assert await backend.get("market") is None


async def test_sync_lease_and_webhook_rate_limit(backend: MongoDefinitionRepoBackend) -> None:
    await backend.create(DefinitionRepo(id="r", url="https://github.com/o/r.git"))
    assert await backend.claim_sync("r", "a", 60)
    assert not await backend.claim_sync("r", "b", 60)
    assert await backend.claim_sync("r", "a", 60)  # its own holder renews
    await backend.release_sync("r", "b")  # not the holder: no effect
    assert not await backend.claim_sync("r", "b", 60)
    await backend.release_sync("r", "a")
    assert await backend.claim_sync("r", "b", 60)
    assert await backend.note_webhook("r", 10)
    assert not await backend.note_webhook("r", 10)
    # The lease fields never leak into the model.
    assert (await backend.get("r")).id == "r"
