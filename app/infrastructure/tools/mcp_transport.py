"""Client connections for Carrier's MCP consumers."""
from __future__ import annotations

from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import httpx2
from mcp import Client
from mcp.client.sse import sse_client
from mcp.client.streamable_http import streamable_http_client


@asynccontextmanager
async def open_http_mcp(
    url: str,
    *,
    sse: bool = False,
    headers: dict[str, str] | None = None,
    auth: httpx2.Auth | None = None,
    transport: httpx2.AsyncBaseTransport | None = None,
    timeout: httpx2.Timeout | None = None,
) -> AsyncIterator[Client]:
    if sse:
        # The older HTTP+SSE transport uses the initialize handshake.
        async with Client(sse_client(url, headers=headers, auth=auth), mode="legacy") as client:
            yield client
        return

    async with httpx2.AsyncClient(
        headers=headers, auth=auth, transport=transport,
        timeout=timeout or httpx2.Timeout(30.0, read=300.0),
    ) as http_client:
        async with Client(streamable_http_client(url, http_client=http_client)) as client:
            yield client
