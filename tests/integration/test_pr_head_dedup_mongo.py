"""``dedupe: pr_head`` against a real MongoDB: the unique partial index, the
lookup, key permanence across terminal states, and the cleanup script keying
the run it keeps."""
from __future__ import annotations

import importlib.util
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pytest
from motor.motor_asyncio import AsyncIOMotorClient

from app.application.github_events import pr_head_key
from app.domain.models.graph_run import GraphRun
from app.infrastructure.persistence.mongo import DuplicatePrHeadError, MongoGraphRunRepository

_URI = "mongodb://localhost:27017"
_DB = "test_pr_head_dedup"
_KEY = "acme/api:7:" + "a" * 40

pytestmark = pytest.mark.asyncio


@pytest.fixture
async def env():
    client = AsyncIOMotorClient(_URI)
    db = client[_DB]
    await db["graph_runs"].delete_many({})
    await db["quota_locks"].delete_many({})
    repo = MongoGraphRunRepository(db["graph_runs"])
    await repo.ensure_indexes()
    yield repo, db
    client.close()


def _run(run_id, key=None, status="running", graph_id="dependabot-fix"):
    return GraphRun(id=run_id, graph_id=graph_id, status=status, user_request="r", pr_head_dedup_key=key)


async def test_unique_index_rejects_second_keyed_create(env):
    repo, _ = env
    await repo.create(_run("r1", _KEY))
    with pytest.raises(DuplicatePrHeadError):
        await repo.create(_run("r2", _KEY))
    # another workflow, or no key, is unaffected
    await repo.create(_run("r3", _KEY, graph_id="other"))
    await repo.create(_run("r4"))
    await repo.create(_run("r5"))


async def test_find_by_pr_head_key(env):
    repo, _ = env
    assert await repo.find_by_pr_head_key("dependabot-fix", _KEY) is None
    await repo.create(_run("r1", _KEY))
    found = await repo.find_by_pr_head_key("dependabot-fix", _KEY)
    assert found is not None and found.id == "r1"
    assert await repo.find_by_pr_head_key("other", _KEY) is None


@pytest.mark.parametrize("terminal", ["cancelled", "failed"])
async def test_key_kept_after_update_to_terminal_state(env, terminal):
    repo, db = env
    await repo.create(_run("r1", _KEY))
    stored = await repo.get("r1")
    stored.status = terminal
    await repo.update(stored)
    doc = await db["graph_runs"].find_one({"_id": "r1"})
    assert doc["status"] == terminal and doc["pr_head_dedup_key"] == _KEY
    found = await repo.find_by_pr_head_key("dependabot-fix", _KEY)
    assert found is not None and found.id == "r1"
    with pytest.raises(DuplicatePrHeadError):
        await repo.create(_run("r2", _KEY))



async def test_find_active_for_pr_any_head(env):
    repo, _ = env
    assert await repo.find_active_for_pr("dependabot-fix", "acme/api", 7) is None
    await repo.create(_run("r1", _KEY))
    found = await repo.find_active_for_pr("dependabot-fix", "acme/api", 7)
    assert found is not None and found.id == "r1"
    # Another PR, another repo whose name starts the same, another workflow: no.
    assert await repo.find_active_for_pr("dependabot-fix", "acme/api", 70) is None
    assert await repo.find_active_for_pr("dependabot-fix", "acme/ap", 7) is None
    assert await repo.find_active_for_pr("other", "acme/api", 7) is None
    # Once the run has ended, the PR is free again.
    stored = await repo.get("r1")
    stored.status = "completed"
    await repo.update(stored)
    assert await repo.find_active_for_pr("dependabot-fix", "acme/api", 7) is None

# ── cleanup script ───────────────────────────────────────────────────────────

def _load_script():
    path = Path(__file__).resolve().parents[2] / "scripts" / "cancel_duplicate_dependabot_runs.py"
    spec = importlib.util.spec_from_file_location("cancel_dupes_script", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


async def _seed(repo, db, run_id, sha_char, status, age_minutes, pr=7):
    await repo.create(_run(run_id, None, status=status))
    await db["graph_runs"].update_one(
        {"_id": run_id},
        {"$set": {
            "user_request": f"acme/api#{pr} @ {sha_char * 40}",
            "created_at": datetime.now(timezone.utc) - timedelta(minutes=age_minutes),
        }},
    )


async def test_script_dry_run_changes_nothing(env):
    repo, db = env
    script = _load_script()
    await _seed(repo, db, "a", "a", "waiting_quota", 10)
    await _seed(repo, db, "b", "a", "waiting_quota", 5)
    report = await script.process(db, apply=False)
    assert report["keys_written"] == []
    assert (await db["graph_runs"].find_one({"_id": "a"}))["status"] == "waiting_quota"


async def test_script_keeps_newest_waiting_and_writes_key(env):
    repo, db = env
    script = _load_script()
    await _seed(repo, db, "old", "a", "waiting_quota", 10)
    await _seed(repo, db, "new", "a", "waiting_quota", 5)
    report = await script.process(db, apply=True)
    key = pr_head_key("acme/api", "7", "a" * 40)
    assert report["keys_written"] == [key]
    runs = {d["_id"]: d async for d in db["graph_runs"].find({})}
    assert runs["new"]["status"] == "waiting_quota" and runs["new"]["pr_head_dedup_key"] == key
    assert runs["old"]["status"] == "cancelled"
    # the key now blocks another run for the same SHA
    with pytest.raises(DuplicatePrHeadError):
        await repo.create(_run("again", key))


async def test_script_prefers_running_and_never_flips_running(env):
    repo, db = env
    script = _load_script()
    await _seed(repo, db, "run-old", "b", "running", 20)
    await _seed(repo, db, "wait-new", "b", "waiting_quota", 1)
    await _seed(repo, db, "run-2", "b", "running", 15)
    report = await script.process(db, apply=True)
    runs = {d["_id"]: d async for d in db["graph_runs"].find({})}
    assert runs["run-2"]["status"] == "running" and runs["run-old"]["status"] == "running"
    assert runs["run-2"].get("pr_head_dedup_key") == pr_head_key("acme/api", "7", "b" * 40)  # newest active kept
    assert runs["wait-new"]["status"] == "cancelled"
    assert report["running_untouched"] == ["run-old"]


async def test_script_never_cancels_waiting_agent_or_approval(env):
    repo, db = env
    script = _load_script()
    await _seed(repo, db, "agent", "d", "waiting_agent", 20)
    await _seed(repo, db, "approval", "d", "waiting_approval", 15)
    await _seed(repo, db, "wait-new", "d", "waiting_quota", 1)
    report = await script.process(db, apply=True)
    runs = {d["_id"]: d async for d in db["graph_runs"].find({})}
    assert runs["agent"]["status"] == "waiting_agent"
    assert runs["approval"]["status"] == "waiting_approval"
    assert runs["wait-new"]["status"] == "cancelled"
    assert report["running_untouched"] == ["approval"]


async def test_script_key_conflict_keeps_holder(env):
    repo, db = env
    script = _load_script()
    key = pr_head_key("acme/api", "7", "c" * 40)
    await _seed(repo, db, "holder", "c", "waiting_quota", 10)
    await db["graph_runs"].update_one({"_id": "holder"}, {"$set": {"pr_head_dedup_key": key}})
    await _seed(repo, db, "newer", "c", "waiting_quota", 1)
    await script.process(db, apply=True)
    runs = {d["_id"]: d async for d in db["graph_runs"].find({})}
    assert runs["holder"]["status"] == "waiting_quota"
    assert runs["newer"]["status"] == "cancelled"


async def test_script_key_conflict_never_cancels_protected_keep(env):
    repo, db = env
    script = _load_script()
    key = pr_head_key("acme/api", "7", "e" * 40)
    # The key is held by a terminal run outside the group, so the whole group
    # would be cancelled, including the kept waiting_approval run.
    await repo.create(_run("holder", key, status="completed"))
    await _seed(repo, db, "older", "e", "waiting_quota", 10)
    await _seed(repo, db, "approval", "e", "waiting_approval", 1)
    await _seed(repo, db, "child", "e", "waiting_quota", 1)
    await db["graph_runs"].update_one({"_id": "child"}, {"$set": {"parent_run_id": "approval", "user_request": "x"}})
    await db["quota_locks"].insert_one({"_id": "lock", "queue": [{"run_id": "approval"}, {"run_id": "older"}]})
    report = await script.process(db, apply=True)
    runs = {d["_id"]: d async for d in db["graph_runs"].find({})}
    assert runs["approval"]["status"] == "waiting_approval"
    assert runs["child"]["status"] == "waiting_quota"
    assert runs["older"]["status"] == "cancelled"
    assert "approval" not in report["cancelled"] and "child" not in report["cancelled"]
    lock = await db["quota_locks"].find_one({"_id": "lock"})
    assert [e["run_id"] for e in lock["queue"]] == ["approval"]
