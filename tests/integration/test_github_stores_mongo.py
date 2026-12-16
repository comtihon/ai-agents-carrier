"""GitHub integration stores against a real MongoDB (skipped without one):
installations and the expiring claims (deliveries, install states, rule runs)."""
from __future__ import annotations

import pytest

from app.infrastructure.persistence.claims import MongoClaimStore
from app.infrastructure.persistence.github_installation_backend import MongoInstallationStore

_URI = "mongodb://localhost:27017"
_DB = "test_langgraph_integration"


@pytest.fixture
async def installations():
    store = MongoInstallationStore(_URI, _DB)
    await store._col.delete_many({})
    yield store
    await store._col.delete_many({})


@pytest.fixture
async def claims():
    store = MongoClaimStore(_URI, _DB, "test_github_claims")
    await store._col.delete_many({})
    await store.ensure_indexes()
    yield store
    await store._col.delete_many({})


async def test_installation_upsert_keeps_created_at_and_round_trips(installations):
    await installations.upsert(42, {"account": "acme", "repositories": ["acme/api"], "created_by": "admin"})
    first = await installations.get(42)
    await installations.upsert(42, {"repositories": ["acme/api", "acme/web"], "suspended": True})
    second = await installations.get(42)
    assert second.installation_id == 42 and second.account == "acme" and second.suspended
    assert second.repositories == ["acme/api", "acme/web"] and second.created_by == "admin"
    assert second.created_at == first.created_at and second.created_at.tzinfo is not None
    assert [i.installation_id for i in await installations.list_all()] == [42]
    assert await installations.delete(42) and not await installations.delete(42)
    assert await installations.get(42) is None


async def test_a_delivery_is_claimed_once_and_can_be_given_back(claims):
    assert await claims.claim("delivery:guid-1", 60)
    assert not await claims.claim("delivery:guid-1", 60)
    await claims.release("delivery:guid-1")
    assert await claims.claim("delivery:guid-1", 60)
    # An expired claim (TTL sweep not yet run) is taken over.
    assert await claims.claim("rule:x", 0) and await claims.claim("rule:x", 60)
