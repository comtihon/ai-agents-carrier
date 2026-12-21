"""Integration tests for runner_workspaces: Mongo-backed add/remove + update() isolation.

These tests require a running MongoDB instance and are skipped automatically
when one is not reachable.
"""
from __future__ import annotations

import pytest
from motor.motor_asyncio import AsyncIOMotorClient

from app.domain.models.graph_run import GraphRun, RunnerWorkspace
from app.infrastructure.persistence.mongo import MongoGraphRunRepository

_MONGO_URI = "mongodb://localhost:27017"
_TEST_DB = "test_runner_workspaces_mongo"

pytestmark = pytest.mark.asyncio


@pytest.fixture
async def repo():
    client = AsyncIOMotorClient(_MONGO_URI, serverSelectionTimeoutMS=1500)
    collection = client[_TEST_DB]["runs"]
    await collection.delete_many({})
    r = MongoGraphRunRepository(collection)
    yield r
    await collection.delete_many({})
    client.close()


async def test_add_runner_workspace_survives_full_update(repo):
    """add_runner_workspace writes to a separate field; update() must NOT overwrite it."""
    run = GraphRun(id="r1", graph_id="g", user_request="hi", status="running")
    await repo.create(run)

    ws = RunnerWorkspace(step_id="step1", runner_id="runner-1", dir="/ws/r1")
    await repo.add_runner_workspace("r1", ws)

    # Now do a full-document update (simulates the graph loop completing a step)
    run.status = "completed"
    await repo.update(run)

    # Reload and check runner_workspaces survived
    loaded = await repo.get("r1")
    assert loaded is not None
    assert len(loaded.runner_workspaces) == 1
    rw = loaded.runner_workspaces[0]
    assert rw.runner_id == "runner-1"
    assert rw.dir == "/ws/r1"
    assert rw.step_id == "step1"


async def test_add_runner_workspace_idempotent(repo):
    """Adding the same (runner_id, dir) twice must not create duplicate entries."""
    run = GraphRun(id="r2", graph_id="g", user_request="hi", status="running")
    await repo.create(run)

    ws = RunnerWorkspace(step_id="step1", runner_id="runner-1", dir="/ws/r2")
    await repo.add_runner_workspace("r2", ws)
    await repo.add_runner_workspace("r2", ws)  # duplicate

    loaded = await repo.get("r2")
    assert loaded is not None
    assert len(loaded.runner_workspaces) == 1


async def test_remove_runner_workspaces(repo):
    """remove_runner_workspaces drops the matched entries."""
    run = GraphRun(id="r3", graph_id="g", user_request="hi", status="running")
    await repo.create(run)

    ws1 = RunnerWorkspace(step_id="s1", runner_id="runner-1", dir="/ws/r3/step1")
    ws2 = RunnerWorkspace(step_id="s2", runner_id="runner-1", dir="/ws/r3/step2")
    await repo.add_runner_workspace("r3", ws1)
    await repo.add_runner_workspace("r3", ws2)

    await repo.remove_runner_workspaces("r3", [("runner-1", "/ws/r3/step1")])

    loaded = await repo.get("r3")
    assert loaded is not None
    assert len(loaded.runner_workspaces) == 1
    assert loaded.runner_workspaces[0].dir == "/ws/r3/step2"


async def test_update_does_not_include_runner_workspaces_in_set(repo):
    """_to_doc excludes runner_workspaces; a full update does not set it to []."""
    run = GraphRun(id="r4", graph_id="g", user_request="hi", status="running")
    await repo.create(run)

    ws = RunnerWorkspace(step_id="s1", runner_id="runner-1", dir="/ws/r4")
    await repo.add_runner_workspace("r4", ws)

    # Reload into a fresh GraphRun object (runner_workspaces = [] on load,
    # but the DB doc still has the ws entry).
    fresh = await repo.get("r4")
    assert fresh is not None
    assert len(fresh.runner_workspaces) == 1  # loaded from DB

    # Simulate graph loop: update from an in-memory run that may have stale (empty) runner_workspaces
    run_stale = GraphRun(id="r4", graph_id="g", user_request="hi", status="completed")
    # run_stale.runner_workspaces == []  (default)
    await repo.update(run_stale)

    # runner_workspaces must still be in the DB
    after = await repo.get("r4")
    assert after is not None
    assert len(after.runner_workspaces) == 1, (
        "update() must not clobber runner_workspaces written by add_runner_workspace"
    )
