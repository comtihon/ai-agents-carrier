"""gbrain executor stores against a real MongoDB (skipped without one): the
wake push bringing gbrain_events schedules forward (one replica per fire), the
integration pack seed markers, and the new workflow fields."""
from __future__ import annotations

import datetime as dt

import pytest

from app.application.schedules import ScheduleService
from app.infrastructure.persistence.integration_pack_backend import MongoIntegrationPackMarkerStore
from app.infrastructure.persistence.schedule_backend import MongoScheduleBackend

_URI = "mongodb://localhost:27017"
_DB = "test_langgraph_integration"


@pytest.fixture
async def schedules():
    backend = MongoScheduleBackend(_URI, _DB, "test_gbrain_schedules")
    await backend._col.delete_many({})
    await backend.ensure_indexes()
    yield backend
    await backend._col.delete_many({})
    await backend.close()


@pytest.fixture
async def markers():
    store = MongoIntegrationPackMarkerStore(_URI, _DB)
    await store._col.delete_many({})
    await store.ensure_indexes()
    yield store
    await store._col.delete_many({})


async def test_wake_brings_the_brains_trigger_schedules_forward(schedules):
    from app.application.gbrain_events import HANDLER, gbrain_events_schedule

    t0 = dt.datetime(2026, 12, 17, tzinfo=dt.timezone.utc)
    svc = ScheduleService(schedules, owner_id="replica-a")
    for wf, brain in (("wf1", "global"), ("wf2", "team-1")):
        await svc.ensure(gbrain_events_schedule(wf, {"id": "t", "type": "gbrain_events", "poll_interval_s": 600}), now=t0)
        await schedules._col.update_one({"_id": f"{HANDLER}:{wf}:t"}, {"$set": {"state": {"brain_id": brain}}})
    later = t0 + dt.timedelta(seconds=30)
    assert await svc.fire_soon(HANDLER, state_match={"brain_id": "global"}, now=later) == 1
    assert (await schedules.get(f"{HANDLER}:wf1:t")).next_fire_at == later
    assert (await schedules.get(f"{HANDLER}:wf2:t")).next_fire_at == t0 + dt.timedelta(seconds=600)
    # Already due: left alone.
    assert await svc.fire_soon(HANDLER, state_match={"brain_id": "global"}, now=later) == 0
    calls: list[str] = []

    async def handler(fire):
        calls.append(fire.fire_key)
        await fire.save_state({**fire.state, "cursor": "c1"})
        return "ok"

    svc.register_handler(HANDLER, handler)
    peer = ScheduleService(schedules, owner_id="replica-b")
    peer.register_handler(HANDLER, handler)
    fired = await svc.tick(later, wait=True) + await peer.tick(later, wait=True)
    assert len(fired) == 1 and len(calls) == 1
    assert (await schedules.get(f"{HANDLER}:wf1:t")).state == {"brain_id": "global", "cursor": "c1"}


async def test_pack_is_claimed_once(markers):
    assert await markers.claim_seed("gbrain", "global", "1")
    assert not await markers.claim_seed("gbrain", "global", "1")
    await markers.record("gbrain", "global", pack_version="1", workflow_ids=["gbrain-sync-on-change"])
    doc = await markers.get("gbrain", "global")
    assert doc["workflow_ids"] == ["gbrain-sync-on-change"] and doc["seeded_at"] is not None
    await markers.record("gbrain", "t1", pack_version="1", workflow_ids=[])
    assert not await markers.claim_seed("gbrain", "t1", "1")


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
