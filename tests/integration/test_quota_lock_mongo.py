"""Runtime quota locks and their queues on real MongoDB (app.infrastructure.persistence.quota_lock_backend)."""
from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone

import pytest
from motor.motor_asyncio import AsyncIOMotorClient

from app.domain.models.graph_run import GraphRun
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.persistence.quota_lock_backend import MongoQuotaLockStore

_MONGO_URI = "mongodb://localhost:27017"
_TEST_DB = "test_quota_locks"

pytestmark = pytest.mark.asyncio

KEY = "runner:gmk:codex"


@pytest.fixture
async def store():
    client = AsyncIOMotorClient(_MONGO_URI)
    await client[_TEST_DB]["quota_locks"].delete_many({})
    yield MongoQuotaLockStore(_MONGO_URI, _TEST_DB)
    client.close()


def _now() -> datetime:
    return datetime.now(timezone.utc).replace(microsecond=0)


async def test_lock_queue_claim_release(store):
    now = _now()
    until = now + timedelta(hours=1)
    await store.lock(KEY, locked_until=until, kind="usage_limit", message="spent", resets_at=until,
                     run_id="r1", step_id="fix")
    await store.enqueue(KEY, "r2", "fix")
    await store.enqueue(KEY, "r2", "fix")  # once
    await store.lock(KEY, locked_until=until, kind="usage_limit", message="spent", resets_at=until,
                     run_id="r3", step_id="fix")
    lock = await store.get(KEY)
    assert lock is not None and lock.locked_until == until and lock.message == "spent"
    assert [e.run_id for e in lock.queue] == ["r1", "r2", "r3"]
    assert not lock.admits("r1", now) and not lock.admits("r1", until)  # queued, not active

    # Not due: nothing claimed.
    assert await store.claim_next(KEY, now) is None
    head = await store.claim_next(KEY, until)
    assert head is not None and head.run_id == "r1"
    assert await store.claim_next(KEY, until) is None  # one active at a time
    lock = await store.get(KEY)
    assert lock.active.run_id == "r1" and lock.admits("r1", until) and not lock.admits("r2", until)
    assert [e.run_id for e in lock.queue] == ["r2", "r3"]

    # The active run probes and is still limited: back to the head.
    later = until + timedelta(hours=1)
    await store.lock(KEY, locked_until=later, kind="usage_limit", message="still", resets_at=None,
                     run_id="r1", step_id="fix")
    lock = await store.get(KEY)
    assert lock.active is None and [e.run_id for e in lock.queue] == ["r1", "r2", "r3"] and lock.probes == 1

    # Credits added: due now; then each run's step releases the runtime for the next.
    assert await store.unlock(KEY, now)
    for expected in ("r1", "r2", "r3"):
        entry = await store.claim_next(KEY, now)
        assert entry is not None and entry.run_id == expected
        await store.release(KEY, expected)
    assert await store.get(KEY) is None


async def test_requeue_remove_and_clear_active(store):
    now = _now()
    await store.lock(KEY, locked_until=now, kind="usage_limit", message="m", resets_at=None, run_id="r1", step_id="a")
    await store.enqueue(KEY, "r2", "b")
    head = await store.claim_next(KEY, now)
    assert head.run_id == "r1"
    # Not resumed: back at its place, by when it first waited (the head).
    await store.requeue_front(KEY, "r1", "a", head.enqueued_at)
    lock = await store.get(KEY)
    assert lock.active is None and [e.run_id for e in lock.queue] == ["r1", "r2"]
    await store.remove(KEY, "r1")
    assert (await store.claim_next(KEY, now)).run_id == "r2"
    await store.clear_active(KEY, "r2")
    lock = await store.get(KEY)
    assert lock.active is None and lock.queue == []
    await store.delete_if_idle(KEY, now)
    assert await store.get(KEY) is None
    assert not await store.unlock(KEY, now)


async def test_concurrent_claims_resume_one_run(store):
    now = _now()
    await store.lock(KEY, locked_until=now, kind="usage_limit", message="m", resets_at=None, run_id="r1", step_id="a")
    await store.enqueue(KEY, "r2", "a")
    other = MongoQuotaLockStore(_MONGO_URI, _TEST_DB)
    claims = await asyncio.gather(*(s.claim_next(KEY, now) for s in (store, other, store, other)))
    assert [c.run_id for c in claims if c is not None] == ["r1"]


async def test_claim_quota_resume_flips_a_parked_run_once():
    client = AsyncIOMotorClient(_MONGO_URI)
    col = client[_TEST_DB]["graph_runs"]
    await col.delete_many({})
    repo = MongoGraphRunRepository(col)
    await repo.create(GraphRun(id="run-1", graph_id="wf", status="waiting_quota"))
    first, second = await asyncio.gather(repo.claim_quota_resume("run-1"), repo.claim_quota_resume("run-1"))
    assert [r is not None for r in (first, second)].count(True) == 1
    stored = await repo.get("run-1")
    assert stored is not None and stored.status == "running"
    assert await repo.claim_quota_resume("missing") is None
    client.close()


async def test_claim_all_takes_the_queue_in_first_waited_order(store):
    now = _now()
    until = now + timedelta(hours=1)
    await store.lock(KEY, locked_until=until, kind="usage_limit", message="m", resets_at=until,
                     run_id="r2", step_id="a", since=now - timedelta(minutes=5))
    await store.enqueue(KEY, "r3", "a")  # waits from now: last
    await store.enqueue(KEY, "r1", "a", since=now - timedelta(minutes=30))  # waited longest: first
    lock = await store.get(KEY)
    assert [e.run_id for e in lock.queue] == ["r1", "r2", "r3"]
    assert lock.releases_all(until) and not lock.releases_all(now)  # the reset time is known

    assert await store.claim_all(KEY, now) == []  # not due
    entries = await store.claim_all(KEY, until)
    assert [e.run_id for e in entries] == ["r1", "r2", "r3"]
    assert (await store.get(KEY)).queue == [] and await store.claim_all(KEY, until) == []


async def test_a_probe_that_answers_confirms_the_quota_is_back(store):
    now = _now()
    await store.lock(KEY, locked_until=now, kind="credits_exhausted", message="m", resets_at=None,
                     run_id="r1", step_id="a")
    await store.enqueue(KEY, "r2", "a")
    lock = await store.get(KEY)
    assert not lock.confirmed and not lock.releases_all(now)  # no reset time: probe first
    assert (await store.claim_next(KEY, now)).run_id == "r1"
    await store.release(KEY, "r1")
    lock = await store.get(KEY)
    assert lock.confirmed and lock.releases_all(now)
    # A new limit is not confirmed any more.
    await store.lock(KEY, locked_until=now + timedelta(hours=1), kind="usage_limit", message="m", resets_at=None)
    assert not (await store.get(KEY)).confirmed
    assert await store.unlock(KEY, now) and (await store.get(KEY)).confirmed


async def test_claim_all_needs_the_quota_known_back_and_ties_keep_run_order(store):
    now = _now()
    await store.lock(KEY, locked_until=now, kind="credits_exhausted", message="m", resets_at=None)
    same = now - timedelta(minutes=1)
    await store.enqueue(KEY, "rb", "a", same)
    await store.enqueue(KEY, "ra", "a", same)
    assert [e.run_id for e in (await store.get(KEY)).queue] == ["ra", "rb"]
    # Due, but not known to be back (no reset time, no probe answered): nothing taken.
    assert await store.claim_all(KEY, now) == []
    head = await store.claim_next(KEY, now)
    await store.requeue_front(KEY, head.run_id, head.step_id, head.enqueued_at)
    assert (await store.get(KEY)).queue[0].enqueued_at == same  # kept its place in time
    # A probe that failed for another reason does not confirm it.
    assert (await store.claim_next(KEY, now)).run_id == "ra"
    await store.release(KEY, "ra", answered=False)
    lock = await store.get(KEY)
    assert not lock.confirmed and lock.active is None
    assert await store.unlock(KEY, now)
    assert [e.run_id for e in await store.claim_all(KEY, now)] == ["rb"]
