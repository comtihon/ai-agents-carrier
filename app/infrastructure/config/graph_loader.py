from __future__ import annotations

import logging
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any

import yaml

from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.tools.mcp_client import McpToolsProvider

if TYPE_CHECKING:
    from langchain_core.language_models import BaseChatModel
    from langgraph.checkpoint.base import BaseCheckpointSaver
    from app.domain.models.workflow_definition import WorkflowDefinition

logger = logging.getLogger(__name__)


_STEP_TYPE_MAP: dict[str, str] = {
    "llm": "llm",
    "mcp": "fetch",
    "human_approval": "approval",
    "execute": "execute",
    "workflow": "workflow",
    "cron": "cron",
    "http": "http",
    "pubsub": "pubsub",
    "sentry_trigger": "sentry_trigger",
    "github_trigger": "github_trigger",
    "sentry": "sentry",
    "github": "github",
    "langgraph-agent": "agent",
    "claude-agent": "agent",
}


class YamlGraphRegistry:
    def __init__(self, runners: dict[str, YamlGraphRunner]) -> None:
        self._runners = runners

    def get(self, graph_id: str) -> YamlGraphRunner | None:
        return self._runners.get(graph_id)

    def remove(self, graph_id: str) -> None:
        """Drop a runner from the registry (no-op when it is not registered)."""
        self._runners.pop(graph_id, None)

    def list_ids(self) -> list[str]:
        return list(self._runners.keys())

    def list_definitions(self) -> list[dict]:
        result = []
        for runner in self._runners.values():
            source = getattr(runner, "source", None)
            result.append({
                "id": runner.id,
                "name": runner.name,
                "description": runner.description,
                "readonly": runner.readonly,
                "enabled": runner.enabled,
                "visibility": getattr(runner, "visibility", "public"),
                "owner_id": getattr(runner, "owner_id", None),
                "owner_name": getattr(runner, "owner_name", None),
                "team_id": getattr(runner, "team_id", None),
                # Integration workflows are listed only to integration admins
                # (app.application.visibility).
                "integration": getattr(runner, "integration", None),
                "managed_by": getattr(runner, "managed_by", None),
                "default_key": getattr(runner, "default_key", None),
                # Definition repository it came from (docs/definition-repos.md).
                "source": source.model_dump(mode="json") if source is not None else None,
                "grants": [g.model_dump(mode="json") for g in getattr(runner, "grants", None) or []],
                "steps": [
                    {
                        "id": s["id"],
                        "type": _STEP_TYPE_MAP.get(s.get("type", "llm"), s.get("type", "llm")),
                        "name": s.get("name", s["id"]),
                        "description": s.get("description"),
                    }
                    for s in runner.steps
                ],
            })
        return result


def _copy_ownership(runner: YamlGraphRunner, definition: WorkflowDefinition) -> None:
    runner.visibility = definition.visibility
    runner.owner_id = definition.owner_id
    runner.owner_name = definition.owner_name
    runner.team_id = definition.team_id
    runner.grants = list(definition.grants)
    runner.integration = definition.integration
    runner.managed_by = definition.managed_by
    runner.default_key = definition.default_key
    runner.source = definition.source


def build_registry_from_definitions(
    definitions: list[WorkflowDefinition],
    llm: Any,
    mcp_tools_provider: McpToolsProvider,
    openhands: OpenHandsAdapter | None = None,
    run_repository: Any = None,
    llm_factory: Callable[[str | None, str | None], BaseChatModel] | None = None,
    checkpointer: BaseCheckpointSaver | None = None,
) -> YamlGraphRegistry:
    """Build a YamlGraphRegistry from an already-loaded list of WorkflowDefinitions.

    Used by the application container's startup() to populate the runner registry
    from whatever backend is configured (local files or MongoDB).
    """
    runners: dict[str, YamlGraphRunner] = {}
    for defn in definitions:
        try:
            runner = YamlGraphRunner(
                defn.to_raw_dict(),
                llm=llm,
                llm_factory=llm_factory,
                mcp_tools_provider=mcp_tools_provider,
                openhands=openhands,
                checkpointer=checkpointer,
            )
            runner.readonly = defn.readonly
            runner.enabled = defn.enabled
            _copy_ownership(runner, defn)
            runners[runner.id] = runner
            logger.info("Loaded workflow '%s' from backend", runner.id)
        except Exception:
            logger.exception("Failed to build runner for workflow '%s'", defn.id)

    registry = YamlGraphRegistry(runners)
    for runner in runners.values():
        runner._registry = registry
        runner._run_repository = run_repository
    return registry


def build_runner_from_definition(
    definition: WorkflowDefinition,
    llm: Any,
    mcp_tools_provider: McpToolsProvider,
    registry: YamlGraphRegistry,
    run_repository: Any = None,
    openhands: OpenHandsAdapter | None = None,
    llm_factory: Callable[[str | None, str | None], BaseChatModel] | None = None,
    checkpointer: BaseCheckpointSaver | None = None,
) -> YamlGraphRunner:
    """Build a single YamlGraphRunner from a WorkflowDefinition and inject dependencies."""
    runner = YamlGraphRunner(
        definition.to_raw_dict(),
        llm=llm,
        llm_factory=llm_factory,
        mcp_tools_provider=mcp_tools_provider,
        openhands=openhands,
        checkpointer=checkpointer,
    )
    runner.readonly = definition.readonly
    runner.enabled = definition.enabled
    _copy_ownership(runner, definition)
    runner._registry = registry
    runner._run_repository = run_repository
    return runner


def load_yaml_graphs(
    directory: str,
    llm: Any,
    mcp_tools_provider: McpToolsProvider,
    openhands: OpenHandsAdapter | None = None,
    run_repository: Any = None,
    llm_factory: Callable[[str | None, str | None], BaseChatModel] | None = None,
    checkpointer: BaseCheckpointSaver | None = None,
) -> YamlGraphRegistry:
    path = Path(directory)
    runners: dict[str, YamlGraphRunner] = {}

    if not path.exists():
        logger.info("Graph definitions directory '%s' not found — no YAML graphs loaded.", directory)
        return YamlGraphRegistry(runners)

    for yaml_file in sorted(path.glob("*.yaml")):
        try:
            definition = yaml.safe_load(yaml_file.read_text())
            runner = YamlGraphRunner(
                definition,
                llm=llm,
                llm_factory=llm_factory,
                mcp_tools_provider=mcp_tools_provider,
                openhands=openhands,
                checkpointer=checkpointer,
            )
            runners[runner.id] = runner
            logger.info("Loaded YAML graph '%s' from %s", runner.id, yaml_file.name)
        except Exception:
            logger.exception("Failed to load YAML graph from %s", yaml_file)

    registry = YamlGraphRegistry(runners)

    # Two-pass: inject registry and run_repository into every runner so that
    # workflow steps can look up child runners and persist child runs.
    for runner in runners.values():
        runner._registry = registry
        runner._run_repository = run_repository

    return registry
