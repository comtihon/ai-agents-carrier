"""Tests for the /mcp/datasources MCPServer tool surface."""
from __future__ import annotations

import pytest

from app.api.mcp.datasources_server import (
    build_datasources_mcp,
    rebuild_datasource_tools,
    tool_name_for,
)
from app.domain.models.data_source_definition import DataSourceDefinition
from app.infrastructure.datasources.executor import DataSourceExecutor
from tests.test_datasources_api import InMemoryDataSourceBackend


def _definition(source_id: str = "github") -> DataSourceDefinition:
    return DataSourceDefinition.model_validate({
        "id": source_id,
        "name": "GitHub",
        "description": "Code host",
        "base_url": "https://api.github.com",
        "operations": [
            {
                "name": "list_repos",
                "path": "/users/{params.owner}/repos",
                "params": [
                    {"name": "owner", "description": "GitHub login"},
                    {"name": "limit", "type": "number", "required": False},
                ],
            },
            # Dependent operation — its upstream must stay out of the schema.
            {"name": "languages", "path": "/repos/{list_repos.name}/languages"},
        ],
    })


class _Container:
    def __init__(self, backend) -> None:
        self.data_source_backend = backend
        self.data_source_executor = DataSourceExecutor()


@pytest.fixture
def mcp():
    return build_datasources_mcp()


async def test_tool_naming_and_params_only_schema(mcp):
    backend = InMemoryDataSourceBackend()
    await backend.create(_definition())
    container = _Container(backend)

    await rebuild_datasource_tools(mcp, backend, lambda: container)
    tools = {t.name: t for t in await mcp.list_tools()}

    assert set(tools) == {"ds_github_list_repos", "ds_github_languages"}
    assert tool_name_for("github", "list_repos") == "ds_github_list_repos"

    schema = tools["ds_github_list_repos"].input_schema
    assert set(schema["properties"]) == {"owner", "limit"}
    assert schema["required"] == ["owner"]

    # Dependencies are invisible: the dependent tool takes no inputs.
    assert tools["ds_github_languages"].input_schema.get("properties", {}) == {}


async def test_tool_names_sanitise_dots_and_slashes(mcp):
    backend = InMemoryDataSourceBackend()
    await backend.create(_definition(source_id="my.data source"))
    await rebuild_datasource_tools(mcp, backend, lambda: _Container(backend))
    names = {t.name for t in await mcp.list_tools()}
    assert "ds_my_data_source_list_repos" in names


async def test_rebuild_reflects_crud_changes(mcp):
    backend = InMemoryDataSourceBackend()
    container = _Container(backend)

    await rebuild_datasource_tools(mcp, backend, lambda: container)
    assert await mcp.list_tools() == []

    await backend.create(_definition())
    await rebuild_datasource_tools(mcp, backend, lambda: container)
    assert len(await mcp.list_tools()) == 2

    await backend.delete("github")
    await rebuild_datasource_tools(mcp, backend, lambda: container)
    assert await mcp.list_tools() == []


async def test_tool_call_invokes_executor_at_call_time(mcp, monkeypatch):
    backend = InMemoryDataSourceBackend()
    await backend.create(_definition())
    container = _Container(backend)
    await rebuild_datasource_tools(mcp, backend, lambda: container)

    seen: dict = {}

    async def _fake_execute(source, operation, params):
        seen.update({"source": source.id, "operation": operation, "params": params})
        return {"ok": True}

    monkeypatch.setattr(container.data_source_executor, "execute", _fake_execute)
    await mcp.call_tool("ds_github_list_repos", {"owner": "acme"})

    assert seen == {
        "source": "github",
        "operation": "list_repos",
        "params": {"owner": "acme", "limit": None},
    }


async def test_rebuild_skips_colliding_tool_names_instead_of_overwriting(mcp, caplog):
    """Two sources that sanitize to the same tool name must not silently
    overwrite each other — the second is skipped and logged clearly."""
    backend = InMemoryDataSourceBackend()
    await backend.create(_definition(source_id="my.data"))
    await backend.create(_definition(source_id="my/data"))  # sanitizes to same id
    container = _Container(backend)

    with caplog.at_level("ERROR"):
        await rebuild_datasource_tools(mcp, backend, lambda: container)

    tools = {t.name for t in await mcp.list_tools()}
    # Only the first source's tools survive; the collision is logged, not silent.
    assert tools == {"ds_my_data_list_repos", "ds_my_data_languages"}
    assert any("collision" in rec.message for rec in caplog.records)


async def test_tool_call_reports_missing_source(mcp):
    backend = InMemoryDataSourceBackend()
    await backend.create(_definition())
    container = _Container(backend)
    await rebuild_datasource_tools(mcp, backend, lambda: container)

    await backend.delete("github")
    result = await mcp.call_tool("ds_github_list_repos", {"owner": "acme"})
    assert "not found" in str(result)


# ---------------------------------------------------------------------------
# The seeded google-sheets source on the MCP surface
# ---------------------------------------------------------------------------

def _sheets_definition() -> DataSourceDefinition:
    from app.core.config import Settings
    from app.infrastructure.datasources.google_sheets import google_sheets_template

    template = google_sheets_template(
        Settings(GOOGLE_IMPERSONATE_SA="copilot@example.iam.gserviceaccount.com")
    )
    return DataSourceDefinition.model_validate({
        key: template[key]
        for key in ("id", "name", "description", "kind", "base_url", "auth", "operations")
    })


async def test_google_sheets_operations_become_tools(mcp):
    backend = InMemoryDataSourceBackend()
    await backend.create(_sheets_definition())
    await rebuild_datasource_tools(mcp, backend, lambda: _Container(backend))
    tools = {t.name: t for t in await mcp.list_tools()}

    assert set(tools) == {
        "ds_google-sheets_get_metadata",
        "ds_google-sheets_get_values",
        "ds_google-sheets_batch_get_values",
        "ds_google-sheets_update_values",
        "ds_google-sheets_batch_update_values",
        "ds_google-sheets_append_values",
    }


async def test_google_sheets_tool_descriptions_distinguish_the_operations(mcp):
    """Six tools of one source are useless to a model if they all read alike."""
    backend = InMemoryDataSourceBackend()
    await backend.create(_sheets_definition())
    await rebuild_datasource_tools(mcp, backend, lambda: _Container(backend))
    tools = {t.name: t for t in await mcp.list_tools()}

    read = tools["ds_google-sheets_get_values"].description or ""
    write = tools["ds_google-sheets_append_values"].description or ""
    assert "GET · READ" in read
    assert "Read one range of cells" in read
    assert "POST · WRITE" in write
    assert "Append rows" in write
    assert read != write


async def test_google_sheets_tool_schemas_carry_param_types_and_descriptions(mcp):
    backend = InMemoryDataSourceBackend()
    await backend.create(_sheets_definition())
    await rebuild_datasource_tools(mcp, backend, lambda: _Container(backend))
    tools = {t.name: t for t in await mcp.list_tools()}

    schema = tools["ds_google-sheets_append_values"].input_schema
    assert set(schema["properties"]) == {
        "spreadsheet_id", "range", "values", "value_input_option", "insert_data_option",
    }
    assert sorted(schema["required"]) == ["range", "spreadsheet_id", "values"]
    assert schema["properties"]["values"]["type"] == "array"
    # A declared description reaches the model, so "range" is not a bare name.
    assert "A1 notation" in schema["properties"]["range"]["description"]
    assert "RAW" in schema["properties"]["value_input_option"]["description"]

async def test_reserved_and_invalid_param_names_keep_declared_names(mcp, monkeypatch):
    """A param named like a Python keyword (``from``, ``class``...) or otherwise
    not a valid Python identifier must still register: the tool's schema and the
    executor use the declared names, only the handler signature is renamed."""
    backend = InMemoryDataSourceBackend()
    await backend.create(DataSourceDefinition.model_validate({
        "id": "credits",
        "name": "Credits",
        "base_url": "https://example.test",
        "operations": [{
            "name": "export",
            "path": "/export",
            "params": [
                {"name": "from", "description": "Start date"},
                {"name": "to"},
                {"name": "class", "required": False},
                {"name": "None", "required": False},
                {"name": "_private", "required": False},
                {"name": "page-size", "type": "number", "required": False},
                {"name": "2fa", "required": False},
                # Already taken by a declared param: the renamed one must not clash.
                {"name": "p_import", "required": False},
                {"name": "import", "required": False},
            ],
        }],
    }))
    container = _Container(backend)
    await rebuild_datasource_tools(mcp, backend, lambda: container)

    tools = {t.name: t for t in await mcp.list_tools()}
    assert "ds_credits_export" in tools
    schema = tools["ds_credits_export"].input_schema
    assert set(schema["properties"]) == {
        "from", "to", "class", "None", "_private", "page-size", "2fa", "p_import", "import",
    }
    assert sorted(schema["required"]) == ["from", "to"]
    assert schema["properties"]["from"]["description"] == "Start date"

    seen: dict = {}

    async def _fake_execute(source, operation, params):
        seen.update(params)
        return {"ok": True}

    monkeypatch.setattr(container.data_source_executor, "execute", _fake_execute)
    await mcp.call_tool("ds_credits_export", {
        "from": "2026-01-01", "to": "2026-02-01", "class": "a", "page-size": 5,
        "p_import": "x", "import": "y", "_private": "z", "2fa": "w",
    })
    assert seen == {
        "from": "2026-01-01", "to": "2026-02-01", "class": "a", "None": None,
        "_private": "z", "page-size": 5, "2fa": "w", "p_import": "x", "import": "y",
    }


def test_python_param_names_are_valid_and_unique():
    from app.api.mcp.datasources_server import _python_param_names

    names = ["from", "p_from", "class", "ok", "_x", "a-b", "a.b", "1st", "-", "lambda"]
    mapping = _python_param_names(names)
    assert mapping["ok"] == "ok"
    assert mapping["p_from"] == "p_from"
    assert mapping["from"] not in {"from", "p_from"}
    assert len(set(mapping.values())) == len(names)
    for py in mapping.values():
        assert py.isidentifier() and not py.startswith("_")
