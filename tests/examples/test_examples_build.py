"""Every example workflow and data source in ``examples/`` loads and compiles.

Cheap and dependency-free, so it runs in the normal unit tier: an example that
no longer matches the step schema fails here before anyone copies it.
"""
from __future__ import annotations

from unittest.mock import MagicMock

import pytest
import yaml

from app.domain.models.data_source_definition import DataSourceDefinition, validate_operations
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.config.graph_loader import build_registry_from_definitions, load_yaml_graphs
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.examples.harness import DATASOURCES_DIR, WORKFLOWS_DIR, fake_llm

WORKFLOW_FILES = sorted(WORKFLOWS_DIR.glob("*.yaml"))
DATASOURCE_FILES = sorted(DATASOURCES_DIR.glob("*.yaml"))


def test_there_are_examples() -> None:
    assert len(WORKFLOW_FILES) >= 5
    assert DATASOURCE_FILES


@pytest.mark.parametrize("path", WORKFLOW_FILES, ids=lambda p: p.name)
def test_example_workflow_builds(path) -> None:
    text = path.read_text(encoding="utf-8")
    # The loader reads files with the platform's default encoding.
    assert text.isascii(), f"{path.name} must stay ASCII"
    raw = yaml.safe_load(text)
    assert raw["id"] == path.stem, "file name and workflow id must match"
    assert text.lstrip().startswith("#"), "every example starts with a comment block"

    # The stored-definition path (POST /api/v1/workflows) ...
    definition = WorkflowDefinition.model_validate(raw)
    registry = build_registry_from_definitions(
        [definition], llm=fake_llm("x"), mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )
    runner = registry.get(definition.id)
    assert runner is not None, f"{path.name} failed to compile; see the log for the error"
    assert set(runner.graph.get_graph().nodes) >= {s["id"] for s in raw["steps"]}


def test_directory_loader_loads_every_example() -> None:
    """GRAPH_DEFINITIONS_PATH pointed at examples/workflows loads all of them."""
    registry = load_yaml_graphs(
        str(WORKFLOWS_DIR), llm=fake_llm("x"), mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )
    assert sorted(registry.list_ids()) == sorted(p.stem for p in WORKFLOW_FILES)


def test_workflow_steps_reference_existing_children() -> None:
    ids = {p.stem for p in WORKFLOW_FILES}
    for path in WORKFLOW_FILES:
        for step in yaml.safe_load(path.read_text(encoding="utf-8"))["steps"]:
            if step.get("type") == "workflow":
                assert step["workflow_id"] in ids, f"{path.name}: {step['workflow_id']} is not an example"


@pytest.mark.parametrize("path", DATASOURCE_FILES, ids=lambda p: p.name)
def test_example_datasource_validates(path) -> None:
    raw = yaml.safe_load(path.read_text(encoding="utf-8"))
    source = DataSourceDefinition.model_validate(raw)
    validate_operations(source)
