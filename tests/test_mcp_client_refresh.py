"""Workflow MCP discovery and tool calls through the v2 SDK."""
from __future__ import annotations

import sys
from contextlib import asynccontextmanager
from unittest.mock import MagicMock

import httpx2
import pytest
from mcp import Client, types
from mcp.server import MCPServer, Server, ServerRequestContext
from mcp.server.mcpserver.exceptions import ToolError

from app.core.config import McpIntegrationConfig
from app.infrastructure.tools import mcp_client as mcp_client_module
from app.infrastructure.tools.mcp_client import McpToolsProvider


def _settings_with(**connection: object) -> MagicMock:
    settings = MagicMock()
    settings.get_mcp_integrations.return_value = [
        McpIntegrationConfig(name="test", enabled=True, **connection)
    ]
    return settings


async def test_refresh_discovers_all_pages_and_closes_each_connection(monkeypatch):
    async def list_tools(
        _request: ServerRequestContext, params: types.PaginatedRequestParams | None,
    ) -> types.ListToolsResult:
        cursor = params.cursor if params else None
        name = "second" if cursor else "first"
        return types.ListToolsResult(
            tools=[types.Tool(name=name, input_schema={"type": "object"})],
            next_cursor=None if cursor else "page2",
        )

    server = Server("test", on_list_tools=list_tools)
    openings = closings = 0

    @asynccontextmanager
    async def open_client(_config):
        nonlocal openings, closings
        openings += 1
        async with Client(server) as client:
            yield client
        closings += 1

    monkeypatch.setattr(mcp_client_module, "_open_client", open_client)
    provider = McpToolsProvider(_settings_with(url="http://tools.example.test/mcp"))
    await provider.start()
    await provider.refresh_server("test")
    assert [tool.name for tool in provider.get_tools()] == ["first", "second"]
    assert provider.get_tool_server("second") == "test"
    assert openings == closings == 2

    @asynccontextmanager
    async def disconnected(_config):
        raise ConnectionError("MCP server unavailable")
        yield

    monkeypatch.setattr(mcp_client_module, "_open_client", disconnected)
    with pytest.raises(ConnectionError):
        await provider.refresh_server("test")
    assert [tool.name for tool in provider.get_tools()] == ["first", "second"]


async def test_streamable_http_workflow_tools_preserve_auth_and_result_shape(monkeypatch):
    server = MCPServer("test")

    @server.tool()
    async def echo(value: str) -> dict[str, str]:
        if value == "refused":
            raise ToolError("Request refused")
        return {"value": value}

    inner = server.streamable_http_app(stateless_http=True, json_response=True)
    requests: list[tuple[str, bytes | None]] = []

    async def app(scope, receive, send):
        requests.append((scope["path"], dict(scope["headers"]).get(b"authorization")))
        await inner(scope, receive, send)

    original = httpx2.AsyncClient

    def async_client(**kwargs):
        kwargs["transport"] = httpx2.ASGITransport(app=app, client=("127.0.0.1", 123))
        return original(**kwargs)

    monkeypatch.setattr(httpx2, "AsyncClient", async_client)
    provider = McpToolsProvider(_settings_with(url="http://localhost:8000/mcp", api_key="sk-unit-test-mcp"))
    async with server.session_manager.run():
        await provider.start()
        tool = provider.get_tool("echo")
        assert tool is not None
        assert tool.args_schema["properties"]["value"]["type"] == "string"
        ok = await tool.ainvoke({"type": "tool_call", "name": "echo", "id": "ok", "args": {"value": "hi"}})
        assert ok.artifact == {"structured_content": {"value": "hi"}}
        assert ok.content[0]["type"] == "text"
        denied = await tool.ainvoke({
            "type": "tool_call", "name": "echo", "id": "err", "args": {"value": "refused"},
        })
        assert denied.status == "error"
        assert denied.content[0]["text"] == "Error executing tool echo: Request refused"

    assert requests and set(requests) == {("/mcp", b"Bearer sk-unit-test-mcp")}


async def test_stdio_workflow_tool_runs_with_configured_environment():
    script = """
import os
from mcp.server import MCPServer

server = MCPServer("test")
@server.tool()
def read_mode() -> str:
    return os.environ["UNIT_TEST_MCP_MODE"]

server.run()
"""
    provider = McpToolsProvider(_settings_with(
        transport="stdio", command=sys.executable, args=["-c", script],
        env={"UNIT_TEST_MCP_MODE": "stdio"},
    ))
    await provider.start()
    tool = provider.get_tool("read_mode")
    assert tool is not None
    content = await tool.ainvoke({})
    assert content[0]["text"] == "stdio"


async def test_legacy_sse_workflow_tool():
    import asyncio
    import socket

    import uvicorn

    mcp = MCPServer("test")

    @mcp.tool()
    async def hello() -> str:
        return "legacy SSE"

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
        server = uvicorn.Server(uvicorn.Config(
            mcp.sse_app(), log_level="error", lifespan="off",
        ))
        serving = asyncio.create_task(server.serve(sockets=[listener]))
        try:
            async with asyncio.timeout(5):
                while not server.started:
                    await asyncio.sleep(0.01)
            provider = McpToolsProvider(_settings_with(transport="sse", url=f"http://127.0.0.1:{port}/sse"))
            await provider.start()
            tool = provider.get_tool("hello")
            assert tool is not None
            assert (await tool.ainvoke({}))[0]["text"] == "legacy SSE"
        finally:
            server.should_exit = True
            await serving
