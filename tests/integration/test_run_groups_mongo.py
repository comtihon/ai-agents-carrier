"""``GET /workflows/runs/groups``: runs grouped by workflow, against a real MongoDB.

One group per workflow, the group whose newest run is newest first, each with
its newest run and how many runs completed, failed or are still running. Hidden
workflows (a private one, an integration's to a non-admin) form no group and
are not counted.
"""
from __future__ import annotations

from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, MagicMock

import pytest
from httpx import ASGITransport, AsyncClient

from app.api.app import create_app
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.graph_run import GraphRun
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.persistence.mongo import MongoClientProvider
from app.infrastructure.persistence.workflow_backend import MongoWorkflowBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.integration.test_run_visibility_pagination import _with_test_subject

_DB = "test_langgraph_integration"
_URI = "mongodb://localhost:27017"


@pytest.fixture
async def env():
    settings = Settings(mongodb_uri=_URI, mongodb_database=_DB, environment="test")
    mongo_provider = MongoClientProvider(settings)
    runs = mongo_provider.get_repository()
    await runs._collection.delete_many({})
    workflows = MongoWorkflowBackend(_URI, _DB)
    await workflows._col.delete_many({})

    await workflows.create(WorkflowDefinition(id="build", name="Build", visibility="public", owner_id="alice"))
    await workflows.create(WorkflowDefinition(id="deploy", name="Deploy", visibility="public", owner_id="alice"))
    await workflows.create(WorkflowDefinition(id="secret", visibility="private", owner_id="alice"))
    await workflows.create(WorkflowDefinition(
        id="gbrain-sync", name="gbrain: sync", visibility="public",
        integration="gbrain", managed_by="integration:gbrain",
    ))

    base = datetime(2026, 1, 1, tzinfo=timezone.utc)
    plan = [  # (run id, workflow, status, minutes after base)
        ("b1", "build", "completed", 1),
        ("b2", "build", "failed", 2),
        ("b3", "build", "running", 9),
        ("d1", "deploy", "completed", 5),
        ("d2", "deploy", "waiting_approval", 6),
        ("s1", "secret", "completed", 20),
        ("g1", "gbrain-sync", "completed", 30),
    ]
    for run_id, wf, status, minutes in plan:
        snapshot = (await workflows.get(wf)).model_dump(mode="json")
        run = GraphRun(id=run_id, graph_id=wf, user_request=run_id, status=status, workflow_definition=snapshot)
        run.created_at = base + timedelta(minutes=minutes)
        await runs.create(run)
    # A dynamic job's attempt is its parent's, never a group of its own.
    job = GraphRun(id="j1", graph_id="build", status="failed", kind="job", parent_run_id="b3")
    job.created_at = base + timedelta(minutes=40)
    await runs.create(job)

    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    container = ApplicationContainer(
        settings=settings,
        llm=MagicMock(),
        mcp_tools_provider=mcp,
        yaml_graph_registry=YamlGraphRegistry({}),
        mongo_provider=mongo_provider,
        run_repository=runs,
        openhands=MagicMock(spec=OpenHandsAdapter),
        workflow_backend=workflows,
    )
    container.refresh_runner = AsyncMock()
    app = create_app()
    app.state.container = container
    async with AsyncClient(transport=ASGITransport(app=_with_test_subject(app)), base_url="http://test") as client:
        yield client
    await workflows.close()
    await mongo_provider.close()


async def _groups(client, user, **params):
    resp = await client.get("/api/v1/workflows/runs/groups", params=params, headers={"X-Test-User": user})
    assert resp.status_code == 200, resp.text
    return resp.json()


async def test_runs_are_grouped_by_workflow_newest_group_first(env):
    page = await _groups(env, "bob")
    assert page["total"] == 2
    build, deploy = page["groups"]
    assert build["workflow_id"] == "build" and build["workflow_name"] == "Build"
    assert build["latest"]["id"] == "b3"
    assert build["counts"] == {"completed": 1, "failed": 1, "running": 1}
    assert build["total"] == 3
    assert deploy["latest"]["id"] == "d2"
    assert deploy["counts"] == {"completed": 1, "failed": 0, "running": 1}
    assert build["workflow_integration"] is None


async def test_groups_page_and_admins_see_integration_workflows_marked(env):
    first = await _groups(env, "admin", limit=2, offset=0)
    assert first["total"] == 4
    assert [g["workflow_id"] for g in first["groups"]] == ["gbrain-sync", "secret"]
    gbrain = first["groups"][0]
    assert gbrain["workflow_integration"] == "gbrain"
    assert gbrain["latest"]["workflow_managed_by"] == "integration:gbrain"
    second = await _groups(env, "admin", limit=2, offset=2)
    assert [g["workflow_id"] for g in second["groups"]] == ["build", "deploy"]


async def test_groups_exclude_and_search(env):
    page = await _groups(env, "bob", exclude_workflow_ids=["build"])
    assert [g["workflow_id"] for g in page["groups"]] == ["deploy"]
    page = await _groups(env, "bob", search="d1")
    assert [(g["workflow_id"], g["latest"]["id"], g["total"]) for g in page["groups"]] == [("deploy", "d1", 1)]
