from __future__ import annotations

import logging
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from typing import Any

from langchain_core.messages.content import (
    FileContentBlock,
    ImageContentBlock,
    TextContentBlock,
    create_file_block,
    create_image_block,
    create_text_block,
)
from langchain_core.tools import BaseTool, StructuredTool, ToolException
from mcp import Client, StdioServerParameters, types

from app.core.config import Settings
from app.infrastructure.tools.mcp_transport import open_http_mcp

logger = logging.getLogger(__name__)


@asynccontextmanager
async def _open_client(config: dict[str, Any]) -> AsyncIterator[Client]:
    if config["transport"] == "stdio":
        params = StdioServerParameters(
            command=config["command"], args=config["args"] or [], env=config.get("env"),
        )
        async with Client(params) as client:
            yield client
        return

    async with open_http_mcp(
        config["url"], sse=config["transport"] == "sse",
        headers=config.get("headers"), auth=config.get("auth"),
    ) as client:
        yield client


_ToolContent = TextContentBlock | ImageContentBlock | FileContentBlock


def _content_block(block: types.ContentBlock) -> _ToolContent:
    if isinstance(block, types.TextContent):
        return create_text_block(text=block.text)
    if isinstance(block, types.ImageContent):
        return create_image_block(base64=block.data, mime_type=block.mime_type)
    if isinstance(block, types.ResourceLink):
        if block.mime_type and block.mime_type.startswith("image/"):
            return create_image_block(url=block.uri, mime_type=block.mime_type)
        return create_file_block(url=block.uri, mime_type=block.mime_type)
    if isinstance(block, types.EmbeddedResource):
        resource = block.resource
        if isinstance(resource, types.TextResourceContents):
            return create_text_block(text=resource.text)
        if resource.mime_type and resource.mime_type.startswith("image/"):
            return create_image_block(base64=resource.blob, mime_type=resource.mime_type)
        return create_file_block(base64=resource.blob, mime_type=resource.mime_type)
    raise NotImplementedError(f"Unsupported MCP content block: {type(block).__name__}")


class _ToolExecutionError(ToolException):
    def __init__(self, content: list[_ToolContent]) -> None:
        super().__init__("MCP tool returned an error with empty content.")
        self.content = content


def _tool_error(error: ToolException) -> list[_ToolContent]:
    if not isinstance(error, _ToolExecutionError):
        raise error
    return error.content or [create_text_block(text=str(error))]


def _adapt_tool(tool: types.Tool, config: dict[str, Any]) -> BaseTool:
    async def invoke(**arguments: Any) -> tuple[list[_ToolContent], dict[str, Any] | None]:
        async with _open_client(config) as client:
            result = await client.call_tool(tool.name, arguments)
        content = [_content_block(block) for block in result.content]
        if result.is_error:
            raise _ToolExecutionError(content)
        artifact = (
            {"structured_content": result.structured_content}
            if result.structured_content is not None else None
        )
        return content, artifact

    return StructuredTool(
        name=tool.name, description=tool.description or "", args_schema=tool.input_schema,
        coroutine=invoke, response_format="content_and_artifact", handle_tool_error=_tool_error,
    )


async def _load_tools(config: dict[str, Any]) -> list[BaseTool]:
    tools: list[BaseTool] = []
    cursor: str | None = None
    async with _open_client(config) as client:
        for _ in range(1000):
            page = await client.list_tools(cursor=cursor)
            tools.extend(_adapt_tool(tool, config) for tool in page.tools)
            cursor = page.next_cursor
            if cursor is None:
                return tools
    raise RuntimeError("MCP tools/list exceeded 1000 pages.")



class McpToolsProvider:
    """
    Manages connections to configured MCP servers and exposes their tools
    as LangChain BaseTool instances.

    Lifecycle: call start() once at application startup and stop() at shutdown.
    When no MCP servers are enabled, start() is a no-op and get_tools() returns [].
    """

    def __init__(self, settings: Settings) -> None:
        self._settings = settings
        self._tools: list[BaseTool] = []
        self._tool_server: dict[str, str] = {}  # tool name → server name

    async def start(self) -> None:
        server_configs = self._build_server_configs()
        if not server_configs:
            return
        self._tools = []
        self._tool_server = {}
        for server_name, config in server_configs.items():
            server_tools = await _load_tools(config)
            for tool in server_tools:
                self._tools.append(tool)
                self._tool_server[tool.name] = server_name
            logger.info(
                "MCP server '%s': loaded %d tool(s): %s",
                server_name,
                len(server_tools),
                [t.name for t in server_tools],
            )

    async def stop(self) -> None:
        self._tools = []
        self._tool_server = {}

    def get_tools(self) -> list[BaseTool]:
        return list(self._tools)

    def get_tool(self, name: str) -> BaseTool | None:
        return next((t for t in self._tools if t.name == name), None)

    def get_tool_server(self, name: str) -> str | None:
        """Return the MCP server name that provides the given tool, or None if unknown."""
        return self._tool_server.get(name)

    async def refresh_server(self, name: str) -> None:
        """(Re)connect a single MCP server and swap in its tools atomically.

        Used for servers declared with ``eager_start: false`` and for
        hot-reloading a server whose tool list changed.  Raises on
        connection failure so the caller can retry.
        """
        cfg = self._config_for(name)
        if cfg is None:
            logger.debug("MCP server '%s' is not configured — nothing to refresh", name)
            return
        server_tools = await _load_tools(cfg)
        # Atomic swap: build the new lists first, then rebind.
        tools = [t for t in self._tools if self._tool_server.get(t.name) != name]
        tool_server = {k: v for k, v in self._tool_server.items() if v != name}
        for tool in server_tools:
            tools.append(tool)
            tool_server[tool.name] = name
        self._tools = tools
        self._tool_server = tool_server
        logger.info(
            "MCP server '%s': refreshed with %d tool(s): %s",
            name, len(server_tools), [t.name for t in server_tools],
        )

    def _config_for(self, name: str) -> dict[str, Any] | None:
        """Build the client config for one configured MCP server, or None."""
        for integration in self._settings.get_mcp_integrations():
            if integration.name != name:
                continue
            if integration.transport == "stdio":
                cfg: dict[str, Any] = {
                    "transport": "stdio",
                    "command": integration.command,
                    "args": integration.args,
                }
                if integration.env:
                    cfg["env"] = integration.env
            else:
                cfg = {
                    "transport": integration.transport,
                    "url": integration.url,
                }
                if integration.auth == "github_app":
                    auth = self._github_app_auth(integration.name)
                    if auth is None:
                        return None
                    cfg["auth"] = auth
                else:
                    api_key = integration.resolved_api_key()
                    if api_key:
                        cfg["headers"] = {"Authorization": f"Bearer {api_key}"}
            return cfg
        return None

    def _github_app_auth(self, name: str) -> Any:
        """Per-request GitHub App installation-token auth, or None (warned).

        The token is minted on the first request and re-minted by the provider
        before its one-hour expiry, so long-lived connections and every new
        per-call session carry a current one. Every token is registered with
        the secret masker by the provider.
        """
        if not self._settings.github_app_configured():
            logger.warning(
                "MCP server '%s' uses auth 'github_app' but GITHUB_APP_ID, "
                "GITHUB_APP_INSTALLATION_ID or GITHUB_APP_KMS_KEY_VERSION is not set — skipped",
                name,
            )
            return None
        from app.infrastructure.integrations.github_app import (
            GitHubAppAuth,
            get_github_app_provider,
        )

        settings = self._settings
        return GitHubAppAuth(lambda: get_github_app_provider(settings))

    def _build_server_configs(self) -> dict[str, dict[str, Any]]:
        configs: dict[str, dict[str, Any]] = {}
        for integration in self._settings.get_mcp_integrations():
            # A server declared with eager_start: false is never dialled during
            # startup — an agent-side stdio binary absent from the backend
            # container, or a server this very process hosts and which only
            # answers once startup completes (see refresh_server).
            if not integration.eager_start:
                continue
            cfg = self._config_for(integration.name)
            if cfg is not None:
                configs[integration.name] = cfg
        return configs
