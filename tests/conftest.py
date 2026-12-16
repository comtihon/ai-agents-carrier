from __future__ import annotations

import os

import pytest
from asgi_lifespan import LifespanManager
from httpx import ASGITransport, AsyncClient
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage
from unittest.mock import AsyncMock, MagicMock

from app.api.app import create_app
from app.core.container import ApplicationContainer
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.tools.mcp_client import McpToolsProvider
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.core.config import Settings


def _fake_llm() -> FakeMessagesListChatModel:
    return FakeMessagesListChatModel(
        responses=[AIMessage(content="fake response")]
    )


def _fake_container(registry: YamlGraphRegistry) -> ApplicationContainer:
    settings = Settings(
        llm_provider=None,
        mongodb_uri="mongodb://localhost:27017",
        mongodb_database="test",
    )
    repo = AsyncMock(spec=MongoGraphRunRepository)
    repo.create = AsyncMock()
    repo.update = AsyncMock()
    repo.get = AsyncMock(return_value=None)
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    openhands = MagicMock(spec=OpenHandsAdapter)
    mongo_provider = MagicMock()
    return ApplicationContainer(
        settings=settings,
        llm=_fake_llm(),
        mcp_tools_provider=mcp,
        yaml_graph_registry=registry,
        mongo_provider=mongo_provider,
        run_repository=repo,
        openhands=openhands,
    )


@pytest.fixture
def fake_llm():
    return _fake_llm()


# Keys the from_config tests resolve, bound to the hosts those tests use
# (SECRET_HOST_BINDINGS — app.infrastructure.auth.config_secrets).
_TEST_SECRET_HOST_BINDINGS = {
    key: ["api.github.com", "api.example", "api.test"]
    for key in ("CRM_SERVICE_TOKEN", "JIRA_API_TOKEN", "ROTATED_TOKEN", "SPEC_TOKEN")
}


@pytest.fixture(autouse=True)
def _secret_host_bindings(monkeypatch):
    import json as _json

    from app.core.config import get_settings

    monkeypatch.setenv("SECRET_HOST_BINDINGS", _json.dumps(_TEST_SECRET_HOST_BINDINGS))
    monkeypatch.setattr(get_settings(), "secret_host_bindings", dict(_TEST_SECRET_HOST_BINDINGS))


# The MongoDB-backed tests skip themselves when no server is reachable, so a
# laptop without Mongo still runs the suite. CI's full tier sets
# CARRIER_REQUIRE_MONGO=1 and starts a Mongo service container: there a
# Mongo-related skip means the container is broken, and silently skipping the
# integration tests would report a green run that tested nothing.
@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    outcome = yield
    report = outcome.get_result()
    if (
        report.skipped
        and os.environ.get("CARRIER_REQUIRE_MONGO") == "1"
        and "mongo" in str(report.longrepr).lower()
    ):
        report.outcome = "failed"
        report.longrepr = f"CARRIER_REQUIRE_MONGO=1 but test skipped: {report.longrepr}"
