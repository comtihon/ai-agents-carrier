"""Fixtures for the example-workflow tests; see harness.py for how they fit together."""
from __future__ import annotations

import json
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest

from app.infrastructure.messaging.base import MessagingProvider, PostedMessage
from app.infrastructure.tools.mcp_client import McpToolsProvider
from tests.examples.harness import (
    APPROVALS_CHANNEL,
    BASE_URL,
    SLACK_TOKEN,
    GITHUB_TOKEN,
    AgentStub,
    DataSourceWiring,
    HttpStub,
    McpStub,
    REAL_ASYNC_CLIENT,
    sandbox_supported,
)


@pytest.fixture
def http(monkeypatch: pytest.MonkeyPatch) -> HttpStub:
    stub = HttpStub()

    def factory(*args: Any, **kwargs: Any) -> httpx.AsyncClient:
        # Drop the egress-guarded / real transport: nothing leaves the process.
        kwargs.pop("transport", None)
        return REAL_ASYNC_CLIENT(*args, transport=httpx.MockTransport(stub.handle), **kwargs)

    monkeypatch.setattr(httpx, "AsyncClient", factory)
    return stub


# ── settings, sandbox, runtimes ──────────────────────────────────────────────

@pytest.fixture(autouse=True)
def _example_settings(monkeypatch: pytest.MonkeyPatch) -> None:
    from app.core.config import get_settings

    settings = get_settings()
    monkeypatch.setattr(settings, "slack_bot_token", SLACK_TOKEN)
    monkeypatch.setattr(settings, "slack_approvals_channel", APPROVALS_CHANNEL)
    monkeypatch.setattr(settings, "base_url", BASE_URL)
    monkeypatch.setattr(settings, "mcp_broker_enabled", False)


@pytest.fixture(autouse=True)
def _no_agent_runtime_cleanup(monkeypatch: pytest.MonkeyPatch) -> None:
    """A completed run tears down its agent containers / Helm releases; there are none."""
    import app.services.agent_cleanup as cleanup

    monkeypatch.setattr(cleanup, "cleanup_run_agents", AsyncMock())


@pytest.fixture(autouse=True)
def _python_sandbox(monkeypatch: pytest.MonkeyPatch) -> None:
    if sandbox_supported():
        return
    import app.infrastructure.orchestration.script_sandbox as sandbox

    async def run_in_process(code: str, state: dict[str, Any], **_: Any) -> Any:
        # Same contract as the sandbox: state crosses as JSON, `output` comes back as JSON.
        namespace: dict[str, Any] = {"state": json.loads(json.dumps(state, default=str))}
        exec(compile(code, "<example-step>", "exec"), namespace)  # test stand-in for the sandbox
        return json.loads(json.dumps(namespace.get("output"), default=str))

    monkeypatch.setattr(sandbox, "run_script", run_in_process)


# ── chat provider ────────────────────────────────────────────────────────────

@pytest.fixture
def slack(monkeypatch: pytest.MonkeyPatch) -> MagicMock:
    provider = MagicMock(spec=MessagingProvider)
    provider.name = "slack"
    counter = {"n": 0}

    async def post_message(channel: str, text: str = "", **_: Any) -> PostedMessage:
        counter["n"] += 1
        return PostedMessage(id=f"1700000000.{counter['n']:06d}", channel=channel)

    provider.post_message = AsyncMock(side_effect=post_message)
    import app.infrastructure.messaging as messaging

    monkeypatch.setattr(messaging, "get_provider", lambda name=None: provider)
    return provider


@pytest.fixture
def agents(monkeypatch: pytest.MonkeyPatch) -> AgentStub:
    stub = AgentStub()
    import app.steps.agent_executor as agent_executor

    monkeypatch.setattr(agent_executor, "execute_agent_step", stub.execute)
    return stub


# ── MCP ──────────────────────────────────────────────────────────────────────

@pytest.fixture
def mcp() -> McpStub:
    tools: dict[str, MagicMock] = {}
    provider = MagicMock(spec=McpToolsProvider)
    provider.get_tool = MagicMock(side_effect=lambda name: tools.get(name))
    provider.get_tool_server = MagicMock(return_value="jira")
    provider.get_tools = MagicMock(return_value=[])
    return McpStub(provider=provider, tools=tools)


# ── loading and running ──────────────────────────────────────────────────────


@pytest.fixture
def datasources(monkeypatch: pytest.MonkeyPatch, tmp_path: Any) -> DataSourceWiring:
    """The example data sources, saved the way POST /api/v1/datasources saves them
    (``from_config`` resolved against a bound dummy token), behind the real executor."""
    from app.core.config import get_settings

    settings = get_settings()
    monkeypatch.setenv("GITHUB_READ_TOKEN", GITHUB_TOKEN)
    monkeypatch.setattr(
        settings, "secret_host_bindings",
        {**(settings.secret_host_bindings or {}), "GITHUB_READ_TOKEN": ["api.github.com"]},
    )
    return DataSourceWiring.from_examples(tmp_path / "streams")
