"""MongoInstanceGenerationBackend against a real MongoDB (skipped without one).

Several backend instances stand in for several carrier processes sharing the
document.
"""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone

import pytest

from app.domain.models.instance_generation import InstanceIdentity
from app.infrastructure.persistence.instance_generation_backend import MongoInstanceGenerationBackend

_URI = "mongodb://localhost:27017"
_DB = "test_langgraph_integration"
T0 = datetime(2026, 12, 17, 10, 0, tzinfo=timezone.utc)


def _identity(name: str, revision: str = "") -> InstanceIdentity:
    return InstanceIdentity(instance_id=name, revision=revision, host="h", started_at=T0)


@pytest.fixture
async def processes():
    backends = [MongoInstanceGenerationBackend(_URI, _DB, collection="test_carrier_instances") for _ in range(3)]
    await backends[0]._col.delete_many({})
    yield backends
    await backends[0]._col.delete_many({})
    for b in backends:
        await b.close()


async def test_claims_grow_and_the_last_claim_holds(processes):
    a, b, c = processes
    first = await a.claim(_identity("a", "rev-1"), T0)
    assert first.generation == 1 and first.previous.holder is None
    second = await b.claim(_identity("b", "rev-2"), T0 + timedelta(seconds=1))
    assert second.generation == 2 and second.previous.holder.instance_id == "a"
    state = await c.read()
    assert state.generation == 2 and state.holder.instance_id == "b" and state.holder.revision == "rev-2"
    assert [(g.generation, g.instance_id) for g in state.live] == [(1, "a"), (2, "b")]


async def test_concurrent_first_claims_get_distinct_generations(processes):
    results = await asyncio.gather(*(p.claim(_identity(f"p{i}"), T0) for i, p in enumerate(processes)))
    assert sorted(r.generation for r in results) == [1, 2, 3]
    state = await processes[0].read()
    assert state.generation == 3
    winner = next(r for r in results if r.generation == 3)
    assert state.holder.instance_id == f"p{results.index(winner)}"


async def test_heartbeat_and_release(processes):
    a, b, _ = processes
    await a.claim(_identity("a"), T0)
    await b.claim(_identity("b"), T0)
    later = T0 + timedelta(seconds=30)
    # An older generation refreshes its own entry while it still has one.
    assert await a.heartbeat(1, _identity("a"), later)
    await b.release([1])
    assert not await a.heartbeat(1, _identity("a"), later)
    # The newest re-registers after being pruned.
    await a.release([2])
    assert await b.heartbeat(2, _identity("b"), later)
    [live] = (await a.read()).live
    assert live.generation == 2 and live.heartbeat_at == later


async def test_services_sharing_a_database_have_separate_documents(processes):
    other = MongoInstanceGenerationBackend(_URI, _DB, collection="test_carrier_instances", doc_id="carrier-staging")
    try:
        await processes[0].claim(_identity("a"), T0)
        await processes[0].claim(_identity("b"), T0)
        claimed = await other.claim(_identity("s"), T0)
        assert claimed.generation == 1 and claimed.previous.holder is None
        assert (await processes[1].read()).generation == 2
    finally:
        await other.close()


async def test_claims_are_recorded_for_the_churn_breaker(processes):
    a = processes[0]
    for i in range(25):
        await a.claim(_identity(f"p{i}"), T0 + timedelta(seconds=i))
    claims = (await a.read()).claims
    assert len(claims) == 20 and claims[-1] == T0 + timedelta(seconds=24)
