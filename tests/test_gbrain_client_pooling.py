"""GbrainClient keeps its HTTP connections alive across calls.

One new TCP connection per MCP call drained a NAT gateway of ports (minute
polls of several triggers, each opening and dropping a connection). The
client now holds one pooled httpx client; credential, run id and timeout are
still applied per call.
"""

from __future__ import annotations

import asyncio

import httpx

from app.infrastructure.brain.gbrain_client import GbrainClient, carrier_run
from app.infrastructure.brain.integration import _close_later
from tests.gbrain_fakes import FakeGbrain


async def test_calls_reuse_one_connection_with_per_call_headers() -> None:
    fake = FakeGbrain()
    async with fake.serve_tcp() as url:
        client = GbrainClient(url, "unit-test-key")
        try:
            with carrier_run("run-1"):
                await client.call_tool("get_brain_health")
            first = len(fake.client_ports)
            with carrier_run("run-2"):
                await client.call_tool("get_brain_health")
            await client.call_tool("get_brain_health")
        finally:
            await client.aclose()
    # Every request of all three calls (initialize, call, terminate, ...)
    # came over the same TCP connection.
    assert len(set(fake.client_ports)) == 1, fake.client_ports
    runs = [h.get("x-carrier-run-id") for h in fake.headers]
    assert set(runs[:first]) == {"run-1"}
    assert "run-2" in runs[first:] and runs[-1] is None
    assert all(h.get("authorization") == "Bearer unit-test-key" for h in fake.headers)


async def test_aclose_is_idempotent_and_the_client_reopens() -> None:
    fake = FakeGbrain()
    async with fake.serve_tcp() as url:
        client = GbrainClient(url, "unit-test-key")
        await client.call_tool("get_brain_health")
        await client.aclose()
        await client.aclose()
        assert (await client.call_tool("get_brain_health")) == {"ok": True}
        await client.aclose()
    assert len(set(fake.client_ports)) == 2  # a new connection after the close


async def test_a_replaced_client_is_closed_after_its_grace(monkeypatch) -> None:
    closed = asyncio.Event()

    class Old:
        async def aclose(self) -> None:
            closed.set()

    real_sleep = asyncio.sleep
    monkeypatch.setattr(asyncio, "sleep", lambda s: real_sleep(0))
    _close_later(Old(), 15.0)
    await asyncio.wait_for(closed.wait(), 1)


async def test_guarded_transport_keeps_connections_alive() -> None:
    from app.infrastructure.brain.gbrain_client import KEEPALIVE_EXPIRY_S, pool_limits

    limits = pool_limits()
    assert isinstance(limits, httpx.Limits) and limits.keepalive_expiry == KEEPALIVE_EXPIRY_S
