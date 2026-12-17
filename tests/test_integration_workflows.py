"""Integration workflows: the step-type catalogue, saving gbrain steps, admin-only
visibility, the gbrain pack (seed once, list, recreate) and duplicating a workflow."""
from __future__ import annotations

from pathlib import Path
from unittest.mock import MagicMock

import pytest
from fastapi import HTTPException
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.api.routes import integrations as int_routes
from app.api.routes import workflows as wf_routes
from app.application.integration_workflows import (
    IntegrationPacks,
    load_pack,
    step_catalogue,
    workflow_id_for,
)
from app.application.visibility import ReferenceGuard, VisibilityScopedBackend, can_see
from app.core.config import Settings
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.auth.authorization import Subject, set_current_subject
from app.infrastructure.brain.integration import GbrainIntegration
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.persistence.integration_pack_backend import InMemoryIntegrationPackMarkerStore
from app.infrastructure.persistence.workflow_backend import LocalFilesWorkflowBackend
from app.infrastructure.tools.mcp_client import McpToolsProvider

URL = "http://gbrain.test/mcp"
PACKS = str(Path(__file__).resolve().parents[1] / "graphs" / "integrations")
ADMIN = Subject(id="admin", name="Admin", is_super_admin=True, team_id="t1")
MEMBER = Subject(id="u1", name="User", is_super_admin=False, team_id="t1")


class _Container:
    def __init__(self, tmp_path: Path, *, configured: bool = True) -> None:
        self.settings = Settings(
            mcp_datasources_enabled=False, GBRAIN_URL=URL if configured else "", GBRAIN_API_KEY="unit-test-key",
            INTEGRATION_PACKS_PATH=PACKS,
        )
        self.brain = GbrainIntegration(self.settings, None)
        guard = ReferenceGuard(lambda kind: None, lambda: None)
        self.workflow_backend = VisibilityScopedBackend(LocalFilesWorkflowBackend(str(tmp_path)), "workflow", guard)
        self.agent_backend = None
        self.script_backend = None
        self.integration_pack_markers = InMemoryIntegrationPackMarkerStore()
        self.refreshed: list[str] = []
        self.team_directory = None

    async def refresh_runner(self, workflow_id: str) -> None:
        self.refreshed.append(workflow_id)


@pytest.fixture
def as_subject():
    # Bound inside the async test's own context; cleared after it (a token
    # from another context cannot be reset).
    yield set_current_subject
    set_current_subject(None)


GBRAIN_STEP = {"id": "s", "type": "gbrain_maintenance", "phase": "sync"}


# ── catalogue ────────────────────────────────────────────────────────────────


async def test_catalogue_offers_gbrain_nodes_only_when_active_and_to_admins(tmp_path, as_subject):
    on = _Container(tmp_path)
    off = _Container(tmp_path, configured=False)
    as_subject(ADMIN)
    types = {t["type"]: t for t in await step_catalogue(on)}
    assert types["gbrain_maintenance"]["integration"] == "gbrain" and types["gbrain_events"]["trigger"] is True
    assert {"type", "label", "integration", "trigger"} <= set(types["gbrain_call"])
    assert "gbrain_maintenance" not in {t["type"] for t in await step_catalogue(off)}
    assert "llm" in {t["type"] for t in await step_catalogue(off)}
    as_subject(MEMBER)
    assert "gbrain_maintenance" not in {t["type"] for t in await step_catalogue(on)}


async def test_step_types_route_shape(tmp_path, as_subject):
    as_subject(ADMIN)
    out = await int_routes.list_step_types(_Container(tmp_path))
    assert isinstance(out["step_types"], list) and any(t["type"] == "gbrain_call" for t in out["step_types"])


# ── saving gbrain steps ──────────────────────────────────────────────────────


def _request(permissions=None):
    from app.infrastructure.auth.authorization import Permission

    req = MagicMock()
    req.state.permissions = permissions or frozenset(Permission)
    return req


async def test_saving_gbrain_steps_needs_an_active_integration(tmp_path, as_subject):
    as_subject(ADMIN)
    body = wf_routes.WorkflowDefinitionRequest(id="w1", name="W", steps=[GBRAIN_STEP], visibility="public")
    with pytest.raises(HTTPException) as err:
        await wf_routes.create_workflow(_request(), body, _Container(tmp_path, configured=False))
    assert err.value.status_code == 422 and "not active" in err.value.detail
    container = _Container(tmp_path)
    saved = await wf_routes.create_workflow(_request(), body, container)
    assert saved["integration"] == "gbrain"


async def test_saving_gbrain_steps_needs_an_integration_admin(tmp_path, as_subject):
    as_subject(MEMBER)
    body = wf_routes.WorkflowDefinitionRequest(id="w1", name="W", steps=[GBRAIN_STEP])
    with pytest.raises(HTTPException) as err:
        await wf_routes.create_workflow(_request(), body, _Container(tmp_path))
    assert err.value.status_code == 403 and "super admin" in err.value.detail


async def test_saving_a_misconfigured_gbrain_step_is_refused(tmp_path, as_subject):
    as_subject(ADMIN)
    body = wf_routes.WorkflowDefinitionRequest(
        id="w1", steps=[{"id": "c", "type": "gbrain_call", "operation": "delete_page"}], visibility="public",
    )
    with pytest.raises(HTTPException) as err:
        await wf_routes.create_workflow(_request(), body, _Container(tmp_path))
    assert err.value.status_code == 422 and "not allowed" in err.value.detail


async def test_integration_workflows_are_hidden_from_non_admins(as_subject):
    wf = WorkflowDefinition(id="w", visibility="public", integration="gbrain")
    as_subject(MEMBER)
    assert not can_see(wf) and not can_see({"id": "w", "visibility": "public", "integration": "gbrain"})
    assert can_see(WorkflowDefinition(id="x", visibility="public"))
    as_subject(ADMIN)
    assert can_see(wf)


# ── the pack ─────────────────────────────────────────────────────────────────


def test_every_pack_workflow_builds():
    pack = load_pack(Path(PACKS) / "gbrain", "gbrain")
    assert pack is not None
    keys = {w.default_key for w in pack.workflows}
    assert keys == {
        "sync-on-change", "embed-backfill", "extract-facts", "lint-integrity", "daily-maintenance",
        "dream-synthesize", "dream-patterns", "dream-drift", "dream-enrich-thin",
    }
    assert [a["id"] for a in pack.agents] == ["gbrain-maintainer"]
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    mcp.get_tools = MagicMock(return_value=[])
    for w in pack.workflows:
        runner = YamlGraphRunner(
            {"id": w.default_key, **w.definition},
            llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]), mcp_tools_provider=mcp,
        )
        assert runner._build() is not None, w.default_key


async def test_pack_is_seeded_once_disabled_and_recreate_resets_it(tmp_path, as_subject):
    container = _Container(tmp_path)
    packs = IntegrationPacks(container)
    created = await packs.seed("gbrain", "global")
    assert len(created) == 9 and await packs.seed("gbrain", "global") == []
    inner = container.workflow_backend.inner
    sync = await inner.get(workflow_id_for("gbrain", "sync-on-change", "global"))
    assert sync.enabled is False and sync.managed_by == "integration:gbrain" and sync.integration == "gbrain"
    assert sync.default_key == "sync-on-change" and sync.pack_version == "1"

    as_subject(ADMIN)
    rows = {r["default_key"]: r for r in await int_routes.list_default_workflows("gbrain", None, container)}
    assert rows["sync-on-change"]["state"] == "default" and rows["sync-on-change"]["enabled"] is False

    # The UI's toggle: PUT the full definition with only enabled changed.
    got = await wf_routes.get_workflow(sync.id, container)
    body = wf_routes.WorkflowDefinitionUpdateRequest(
        name=got["name"], description=got["description"], steps=got["steps"], ui=got.get("ui") or {},
        enabled=True,
    )
    await wf_routes.update_workflow(sync.id, _request(), body, container)
    rows = {r["default_key"]: r for r in await int_routes.list_default_workflows("gbrain", None, container)}
    assert rows["sync-on-change"]["state"] == "default" and rows["sync-on-change"]["enabled"] is True

    # An edit makes it "modified"; a deleted one is "missing".
    body.description = "mine"
    saved = await wf_routes.update_workflow(sync.id, _request(), body, container)
    assert saved["managed_by"] == "integration:gbrain"
    await inner.delete(workflow_id_for("gbrain", "lint-integrity", "global"))
    rows = {r["default_key"]: r for r in await int_routes.list_default_workflows("gbrain", None, container)}
    assert rows["sync-on-change"]["state"] == "modified" and rows["lint-integrity"]["state"] == "missing"
    assert rows["lint-integrity"]["workflow_id"] is None

    out = await int_routes.recreate_default_workflows("gbrain", None, container)
    assert workflow_id_for("gbrain", "lint-integrity", "global") in out["created"]
    assert sync.id in out["recreated"]
    rows = {r["default_key"]: r for r in await int_routes.list_default_workflows("gbrain", None, container)}
    assert all(r["state"] == "default" for r in rows.values())
    assert rows["sync-on-change"]["enabled"] is True  # on/off kept


async def test_default_workflow_routes_need_an_integration_admin(tmp_path, as_subject):
    as_subject(MEMBER)
    for call in (
        int_routes.list_default_workflows("gbrain", None, _Container(tmp_path)),
        int_routes.recreate_default_workflows("gbrain", None, _Container(tmp_path)),
    ):
        with pytest.raises(HTTPException) as err:
            await call
        assert err.value.status_code == 403


async def test_default_workflows_of_an_unconfigured_integration(tmp_path, as_subject):
    as_subject(ADMIN)
    with pytest.raises(HTTPException) as err:
        await int_routes.list_default_workflows("gbrain", None, _Container(tmp_path, configured=False))
    assert err.value.status_code == 409
    with pytest.raises(HTTPException) as err:
        await int_routes.list_default_workflows("nope", None, _Container(tmp_path))
    assert err.value.status_code == 404


async def test_team_scope_is_seeded_as_a_team_workflow(tmp_path):
    import json

    container = _Container(tmp_path)
    container.settings = Settings(
        mcp_datasources_enabled=False, GBRAIN_URL="", INTEGRATION_PACKS_PATH=PACKS,
        GBRAIN_TEAMS=json.dumps({"t1": {"url": URL, "api_key": "unit-test-key"}}),
    )
    container.brain = GbrainIntegration(container.settings, None)
    await IntegrationPacks(container).seed("gbrain", "t1")
    wf = await container.workflow_backend.inner.get("gbrain-sync-on-change--t1")
    assert wf.visibility == "team" and wf.team_id == "t1"


# ── duplicate ────────────────────────────────────────────────────────────────


async def test_duplicate_drops_the_pack_marker_and_survives_recreate(tmp_path, as_subject):
    container = _Container(tmp_path)
    await IntegrationPacks(container).seed("gbrain", "global")
    as_subject(ADMIN)
    src = workflow_id_for("gbrain", "daily-maintenance", "global")
    copy = await wf_routes.duplicate_workflow(src, wf_routes.DuplicateWorkflowRequest(name="My pass"), container)
    assert copy["id"] != src and copy["id"].startswith(src + "-copy-")
    assert copy["enabled"] is False and copy["name"] == "My pass"
    assert copy["integration"] == "gbrain" and copy["managed_by"] is None and copy["default_key"] is None
    out = await int_routes.recreate_default_workflows("gbrain", None, container)
    assert copy["id"] not in out["recreated"] + out["created"]
    as_subject(MEMBER)
    assert await container.workflow_backend.get(copy["id"]) is None
    with pytest.raises(HTTPException) as err:
        await wf_routes.duplicate_workflow(copy["id"], None, container)
    assert err.value.status_code == 404


async def test_duplicate_an_ordinary_workflow(tmp_path, as_subject):
    container = _Container(tmp_path)
    await container.workflow_backend.inner.create(
        WorkflowDefinition(id="plain", name="Plain", steps=[{"id": "a", "type": "llm"}], enabled=True),
    )
    as_subject(MEMBER)
    copy = await wf_routes.duplicate_workflow("plain", None, container)
    assert copy["name"] == "Plain (copy)" and copy["enabled"] is False and copy["integration"] is None
    assert copy["owner_id"] == "u1"
