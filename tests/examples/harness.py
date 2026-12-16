"""Harness for running the example workflows in ``examples/workflows`` end to end.

Each example is loaded by the real loader (``load_yaml_graphs``), compiled by
the real graph builder, and driven by the production run driver
(``stream_graph_to_pause``), pausing at approvals and resuming the way the
approve/reject routes do. Only the boundaries are stubbed:

* outbound HTTP (http_call, data sources, Sentry API, approval notifications):
  every ``httpx.AsyncClient`` gets a ``MockTransport`` that routes requests to
  the test's handlers and records them;
* the LLM: ``FakeMessagesListChatModel``;
* agents: the agent runtime is replaced by scripted replies, which still go
  through the real output handling (``_finalize_agent_output``: structured
  extraction, required fields, ``output_mapping``);
* MCP tools, the Slack provider, the run repository: ``spec``'d mocks;
* the python sandbox: the real local sandbox on Linux x86_64 (CI); elsewhere
  it cannot install its seccomp filter, so an in-process stand-in with the
  same contract (JSON state in, ``output`` out) runs the script instead.
"""
from __future__ import annotations

import json
import os
import platform
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import httpx
import yaml
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage, BaseMessage
from langchain_core.outputs import ChatResult
from langchain_core.tools import BaseTool
from langgraph.types import Command
from pydantic import Field

from app.domain.models.graph_run import GraphRun
from app.infrastructure.config.graph_loader import YamlGraphRegistry, load_yaml_graphs
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner, stream_graph_to_pause
from app.infrastructure.persistence.mongo import MongoGraphRunRepository

EXAMPLES_DIR = Path(__file__).resolve().parents[2] / "examples"
WORKFLOWS_DIR = EXAMPLES_DIR / "workflows"
DATASOURCES_DIR = EXAMPLES_DIR / "datasources"
BASE_URL = "https://carrier.test"

# Dummy credentials; nothing here is a real secret.
SLACK_TOKEN = "unit-test-slack-bot-token"
SENTRY_TOKEN = "unit-test-sentry-token"
GITHUB_TOKEN = "unit-test-github-read-token"
APPROVALS_CHANNEL = "C0UNITAPPROVALS"

REAL_ASYNC_CLIENT = httpx.AsyncClient


def example_yaml(name: str) -> dict[str, Any]:
    return yaml.safe_load((WORKFLOWS_DIR / name).read_text(encoding="utf-8"))


# ── outbound HTTP ────────────────────────────────────────────────────────────

@dataclass
class HttpStub:
    """Routes every outbound request to a handler keyed by (method, host, path prefix)."""

    routes: list[tuple[str, str, str, Callable[[httpx.Request], httpx.Response]]] = field(default_factory=list)
    requests: list[httpx.Request] = field(default_factory=list)
    unmatched: list[str] = field(default_factory=list)

    def on(self, method: str, url_prefix: str, reply: Any, status: int = 200) -> None:
        """Answer requests whose URL starts with *url_prefix*. *reply* is a JSON
        value, or a callable taking the request and returning a Response."""
        parsed = httpx.URL(url_prefix)

        def handler(request: httpx.Request) -> httpx.Response:
            if callable(reply):
                return reply(request)
            return httpx.Response(status, json=reply)

        self.routes.append((method.upper(), parsed.host, parsed.path, handler))

    def handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        host = request.url.host
        for method, rhost, prefix, handler in self.routes:
            if request.method == method and host == rhost and request.url.path.startswith(prefix):
                return handler(request)
        self.unmatched.append(f"{request.method} {request.url}")
        return httpx.Response(404, json={"error": "no stub for this request"})

    def sent(self, method: str, url_prefix: str) -> list[httpx.Request]:
        parsed = httpx.URL(url_prefix)
        return [
            r for r in self.requests
            if r.method == method.upper() and r.url.host == parsed.host and r.url.path.startswith(parsed.path)
        ]

    @staticmethod
    def json_body(request: httpx.Request) -> Any:
        return json.loads(request.content or b"null")


def sandbox_supported() -> bool:
    return os.name == "posix" and platform.system() == "Linux" and platform.machine() == "x86_64"


def posted_texts(provider: MagicMock) -> list[tuple[str, str]]:
    return [(c.args[0], c.args[1]) for c in provider.post_message.await_args_list]


# ── data sources ─────────────────────────────────────────────────────────────

@dataclass
class DataSourceWiring:
    backend: AsyncMock
    executor: Any
    store: Any
    sources: dict[str, Any]

    @classmethod
    def from_examples(cls, directory: Path) -> DataSourceWiring:
        from app.core.config import get_settings
        from app.domain.models.data_source_definition import DataSourceDefinition
        from app.infrastructure.auth.config_secrets import resolve_auth_from_config
        from app.infrastructure.datasources.datastream import LocalDiskStreamStore
        from app.infrastructure.datasources.executor import DataSourceExecutor
        from app.infrastructure.persistence.data_source_backend import DataSourceDefinitionBackend

        sources: dict[str, Any] = {}
        for path in sorted(DATASOURCES_DIR.glob("*.yaml")):
            raw = yaml.safe_load(path.read_text(encoding="utf-8"))
            raw["auth"] = resolve_auth_from_config(raw.get("auth"), get_settings(), raw["base_url"])
            source = DataSourceDefinition.model_validate(raw)
            sources[source.id] = source
        backend = AsyncMock(spec=DataSourceDefinitionBackend)
        backend.get = AsyncMock(side_effect=lambda source_id: sources.get(source_id))
        store = LocalDiskStreamStore(directory)
        return cls(backend=backend, executor=DataSourceExecutor(stream_store=store), store=store, sources=sources)

    def attach(self, runner: YamlGraphRunner) -> None:
        runner._data_source_backend = self.backend
        runner._data_source_executor = self.executor
        runner._stream_store = self.store


# ── agents ───────────────────────────────────────────────────────────────────

@dataclass
class AgentStub:
    """Scripted agent replies, keyed by agent_id. A reply is the raw dict the
    agent would return, or an exception to raise (spawn failure, quota...)."""

    replies: dict[str, Any] = field(default_factory=dict)
    calls: list[tuple[str, dict[str, Any]]] = field(default_factory=list)

    async def execute(self, step: dict[str, Any], state: dict[str, Any], agent_backend: Any,
                      run_id: str, callback_base_url: str, **kwargs: Any) -> dict[str, Any]:
        from app.steps.agent_executor import _apply_mapping, _finalize_agent_output

        input_data = _apply_mapping(state, step.get("input_mapping"))
        self.calls.append((step["agent_id"], input_data))
        reply = self.replies[step["agent_id"]]
        if isinstance(reply, Exception):
            raise reply
        return await _finalize_agent_output(
            step, dict(reply), input_data, kwargs["settings"], run_id=run_id, use_meta_llm=False,
        )


@dataclass
class McpStub:
    provider: MagicMock
    tools: dict[str, MagicMock]

    def add(self, name: str, *results: Any) -> MagicMock:
        tool = MagicMock(spec=BaseTool)
        tool.name = name
        tool.ainvoke = AsyncMock(side_effect=list(results) if len(results) > 1 else None,
                                 return_value=results[0] if len(results) == 1 else None)
        self.tools[name] = tool
        return tool

    def inputs(self, name: str) -> list[dict[str, Any]]:
        return [c.args[0] for c in self.tools[name].ainvoke.await_args_list]


class RecordingFakeLLM(FakeMessagesListChatModel):
    """``FakeMessagesListChatModel`` that also keeps every prompt it was sent."""

    prompts: list[list[BaseMessage]] = Field(default_factory=list)

    def _generate(self, messages: list[BaseMessage], stop: list[str] | None = None,
                  run_manager: Any = None, **kwargs: Any) -> ChatResult:
        self.prompts.append(list(messages))
        return super()._generate(messages, stop=stop, run_manager=run_manager, **kwargs)


def fake_llm(*answers: str) -> RecordingFakeLLM:
    """Answers in order (cycling), recording prompts."""
    return RecordingFakeLLM(responses=[AIMessage(content=a) for a in answers])


def run_repository() -> AsyncMock:
    repo = AsyncMock(spec=MongoGraphRunRepository)
    repo.get = AsyncMock(return_value=None)
    return repo


def load_examples(llm: Any, mcp_provider: Any, repo: Any) -> YamlGraphRegistry:
    registry = load_yaml_graphs(str(WORKFLOWS_DIR), llm=llm, mcp_tools_provider=mcp_provider, run_repository=repo)
    for runner_id in registry.list_ids():
        runner = registry.get(runner_id)
        assert runner is not None
        runner._agent_backend = MagicMock()
        runner._callback_base_url = BASE_URL
    return registry


def new_run(runner: YamlGraphRunner, request: str) -> GraphRun:
    now = datetime.now(tz=timezone.utc)
    return GraphRun(
        id=f"run-{runner.id}-{now.timestamp()}",
        graph_id=runner.id,
        user_request=request,
        status="running",
        step_statuses={s["id"]: "pending" for s in runner.steps},
        created_at=now,
        updated_at=now,
    )


async def start(runner: YamlGraphRunner, repo: Any, initial_state: dict[str, Any]) -> GraphRun:
    run = new_run(runner, str(initial_state.get("request", "")))
    await stream_graph_to_pause(runner, run, repo, initial_state, base_url=BASE_URL)
    return run


async def decide(runner: YamlGraphRunner, run: GraphRun, repo: Any, approved: bool, reason: str | None = None) -> None:
    """Resume a run parked at a human_approval, as the approve/reject routes do."""
    assert run.status == "waiting_approval", run.status
    decision: dict[str, Any] = {"approved": approved, "approver_name": "On-call lead", "approver_source": "test"}
    if reason:
        decision["reason"] = reason
    run.status = "running"
    await stream_graph_to_pause(runner, run, repo, Command(resume=decision), base_url=BASE_URL)


def webhook_state(payload: dict[str, Any]) -> dict[str, Any]:
    """The initial state POST /api/v1/webhooks/{id} seeds a run with."""
    return {"request": json.dumps(payload), "trigger_payload": payload}


def ran(run: GraphRun) -> set[str]:
    return {sid for sid, status in run.step_statuses.items() if status == "finished"}
