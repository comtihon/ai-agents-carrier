"""gbrain executor stores against a real MongoDB (skipped without one): the
gbrain_events cursors, the integration pack seed markers, and the named lease
that keeps the gbrain_events poller on one replica."""
from __future__ import annotations

import datetime as dt

import pytest

from app.infrastructure.persistence.gbrain_events_backend import MongoGbrainTriggerStateStore
from app.infrastructure.persistence.integration_pack_backend import MongoIntegrationPackMarkerStore
from app.infrastructure.persistence.runner_backend import MongoRunnerBackend
from app.infrastructure.triggers.periodic import LeasedPeriodicTick

_URI = "mongodb://localhost:27017"
_DB = "test_langgraph_integration"


@pytest.fixture
async def cursors():
    store = MongoGbrainTriggerStateStore(_URI, _DB)
    await store._col.delete_many({})
    await store.ensure_indexes()
    yield store
    await store._col.delete_many({})


@pytest.fixture
async def markers():
    store = MongoIntegrationPackMarkerStore(_URI, _DB)
    await store._col.delete_many({})
    await store.ensure_indexes()
    yield store
    await store._col.delete_many({})


async def test_cursor_round_trip_and_wake(cursors):
    now = dt.datetime(2026, 12, 17, tzinfo=dt.timezone.utc)
    assert await cursors.get("wf", "t") is None
    await cursors.save("wf", "t", brain_id="global", cursor="c1", polled_at=now, initialized=False)
    await cursors.save("wf", "t2", brain_id="team-1", cursor=None, polled_at=now)
    doc = await cursors.get("wf", "t")
    assert doc["cursor"] == "c1" and doc["initialized"] is False and doc["brain_id"] == "global"
    assert await cursors.request_wake("global", now) == 1
    assert (await cursors.get("wf", "t"))["wake_requested_at"] is not None
    assert "wake_requested_at" not in (await cursors.get("wf", "t2"))
    await cursors.forget_workflow("wf")
    assert await cursors.get("wf", "t") is None


async def test_pack_is_claimed_once(markers):
    assert await markers.claim_seed("gbrain", "global", "1")
    assert not await markers.claim_seed("gbrain", "global", "1")
    await markers.record("gbrain", "global", pack_version="1", workflow_ids=["gbrain-sync-on-change"])
    doc = await markers.get("gbrain", "global")
    assert doc["workflow_ids"] == ["gbrain-sync-on-change"] and doc["seeded_at"] is not None
    await markers.record("gbrain", "t1", pack_version="1", workflow_ids=[])
    assert not await markers.claim_seed("gbrain", "t1", "1")


async def test_only_one_replica_holds_the_poller_lease():
    import uuid

    backend = MongoRunnerBackend(_URI, _DB)
    name = f"test_gbrain_poller_{uuid.uuid4().hex[:8]}"
    ran: list[str] = []
    a = LeasedPeriodicTick(name, backend, interval_s=1, lease_s=30, holder="replica-a")
    b = LeasedPeriodicTick(name, backend, interval_s=1, lease_s=30, holder="replica-b")

    async def tick() -> None:
        ran.append("x")

    first = await a.run_once(tick)
    second = await b.run_once(tick)
    assert first != second and ran == ["x"]


async def test_mongo_workflow_backend_keeps_the_integration_fields():
    from app.domain.models.workflow_definition import WorkflowDefinition
    from app.infrastructure.persistence.workflow_backend import MongoWorkflowBackend

    backend = MongoWorkflowBackend(_URI, _DB)
    wf_id = "test-gbrain-pack-fields"
    await backend.delete(wf_id)
    await backend.create(WorkflowDefinition(
        id=wf_id, steps=[{"id": "a", "type": "gbrain_maintenance", "phase": "sync"}], enabled=False,
        integration="gbrain", managed_by="integration:gbrain", default_key="sync-on-change", pack_version="1",
    ))
    got = await backend.get(wf_id)
    assert (got.integration, got.managed_by, got.default_key, got.pack_version) == (
        "gbrain", "integration:gbrain", "sync-on-change", "1",
    )
    await backend.delete(wf_id)
    await backend.close()
