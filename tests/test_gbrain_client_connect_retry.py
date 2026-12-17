"""GbrainClient: a connection that fails before any request reaches gbrain is
retried once; other transport failures are not, and every failure names the
exception class (never the URL or the credential)."""
from __future__ import annotations

import httpx
import pytest

from app.infrastructure.brain import gbrain_client
from app.infrastructure.brain.gbrain_client import GbrainClient, GbrainConnectError, GbrainError


def _client(exc: type[httpx.HTTPError], calls: list[str]) -> GbrainClient:
    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(request.method)
        raise exc("boom https://brain.example.test/mcp", request=request)

    return GbrainClient(
        "https://brain.example.test/mcp",
        "sk-unit-test-key",
        timeout_seconds=5,
        transport=httpx.MockTransport(handler),
    )


async def test_connect_error_is_retried_once(monkeypatch):
    monkeypatch.setattr(gbrain_client, "_CONNECT_RETRY_DELAY_S", 0)
    calls: list[str] = []
    client = _client(httpx.ConnectError, calls)

    with pytest.raises(GbrainConnectError) as info:
        await client.call_tool("search", {"query": "x"})

    assert len(calls) == 2
    assert "connection failed: ConnectError" in str(info.value)
    assert "brain.example.test" not in str(info.value)
    assert "sk-unit-test-key" not in str(info.value)


async def test_read_error_is_not_retried(monkeypatch):
    monkeypatch.setattr(gbrain_client, "_CONNECT_RETRY_DELAY_S", 0)
    calls: list[str] = []
    client = _client(httpx.ReadError, calls)

    with pytest.raises(GbrainError) as info:
        await client.call_tool("search", {"query": "x"})

    assert not isinstance(info.value, GbrainConnectError)
    assert len(calls) == 1
    assert "connection failed: ReadError" in str(info.value)
    assert "brain.example.test" not in str(info.value)


async def test_call_tool_timeout_overrides_the_default(monkeypatch):
    client = GbrainClient("https://brain.example.test/mcp", "sk-unit-test-key", timeout_seconds=15)
    seen: list[float] = []

    async def _once(fn, timeout):
        seen.append(timeout)
        return "ok"

    monkeypatch.setattr(client, "_with_session_once", _once)
    assert await client.call_tool("run_maintenance", {"phase": "chronicle"}, timeout=90) == "ok"
    assert await client.call_tool("search", {"query": "x"}) == "ok"
    assert seen == [90.0, 15.0]
