"""The trigger reconciler's Mongo pieces: its item store, and what it reads
from run documents (usage-limit records, runs started before it existed)."""
from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone

import pytest
from motor.motor_asyncio import AsyncIOMotorClient

from app.application.agent_availability import RunStateAgentAvailability
from app.domain.models.graph_run import GraphRun, RunPause
from app.domain.models.reconcile import ReconcileStatus
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.persistence.reconcile_backend import MongoReconcileStore

_MONGO_URI = "mongodb://localhost:27017"
_TEST_DB = "test_trigger_reconcile"

pytestmark = pytest.mark.asyncio


@pytest.fixture
async def store():
    client = AsyncIOMotorClient(_MONGO_URI)
    await client[_TEST_DB]["trigger_reconcile"].delete_many({})
    s = MongoReconcileStore(_MONGO_URI, _TEST_DB)
    await s.ensure_indexes()
    yield s
    client.close()


@pytest.fixture
async def repo():
    client = AsyncIOMotorClient(_MONGO_URI)
    col = client[_TEST_DB]["graph_runs"]
    await col.delete_many({})
    repository = MongoGraphRunRepository(col)
    await repository.ensure_indexes()
    yield repository
    client.close()


async def test_item_counts_reset_and_give_up_once(store):
    key = "github:fix:acme/api#7"
    kw = dict(source="github", workflow_id="wf", target={"repo": "acme/api", "number": 7}, version="abc")
    await store.record_start(key, run_id="r1", by="event", **kw)
    await asyncio.gather(*(store.record_start(key, run_id=f"r{i}", by="reconciler", **kw) for i in range(2, 5)))
    item = await store.get(key)
    assert item is not None and item.attempts == 3 and item.version == "abc"
    flips = await asyncio.gather(*(store.mark_gave_up(key, "quota") for _ in range(5)))
    assert flips.count(True) == 1
    assert [i.key for i in await store.list_gave_up()] == [key]
    await store.record_start(key, run_id="r9", by="event", **kw)
    item = await store.get(key)
    assert item.attempts == 0 and not item.gave_up and item.last_run_id == "r9"
    await store.reset(key, "def")
    item = await store.get(key)
    assert item.version == "def" and item.last_run_id is None


async def test_status_totals_accumulate(store):
    await store.save_status(ReconcileStatus(source="sentry", last_started=["a"]), started=1, given_up=0)
    await store.save_status(ReconcileStatus(source="sentry", last_started=["b", "c"]), started=2, given_up=1)
    status = await store.get_status("sentry")
    assert status.total_started == 3 and status.total_given_up == 1 and status.last_started == ["b", "c"]
    assert (await store.get_status("github")).total_started == 0


async def test_running_usage_limits_and_latest_triggered_run(repo):
    now = datetime.now(timezone.utc).replace(microsecond=0)
    later = now + timedelta(hours=1)
    await repo.create(GraphRun(
        id="paused", graph_id="wf", status="running",
        pause=RunPause(step_id="fix", agent_id="coder", resume_at=later, since=now),
    ))
    await repo.create(GraphRun(
        id="parked", graph_id="wf", status="running",
        state={"_quota_wait_fix": {"agent_id": "codex", "resume_at": later.isoformat(), "since": now.isoformat()},
               "trigger_payload": {"issue_id": "1"}},
    ))
    await repo.create(GraphRun(id="done", graph_id="wf", status="failed",
                               pause=RunPause(step_id="x", agent_id="old", resume_at=later, since=now)))
    await repo._collection.update_one(
        {"_id": "parked"}, {"$set": {"dynamic": {"d": {"limited": {"agent:qa": later}}}}},
    )
    entries = await repo.running_usage_limits()
    assert {e["run_id"] for e in entries} == {"paused", "parked"}

    avail = RunStateAgentAvailability(repo, None)
    await avail.snapshot()
    assert await avail.is_limited("coder") == later
    assert await avail.is_limited("codex") == later
    assert await avail.is_limited("qa") == later
    assert await avail.is_limited("old") is None

    assert await repo.latest_triggered_run("wf", {"issue_id": "1"}) == ("parked", "running")
    assert await repo.latest_triggered_run("wf", {"issue_id": "2"}) is None
