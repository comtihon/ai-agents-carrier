"""A fake gbrain MCP server implementing the executor contract
(gbrain-carrier-plan CONTRACT.md section 1), for carrier's gbrain tests.

It is a real MCP streamable-http server (FastMCP), served in-process through
``httpx.ASGITransport``, so carrier's :class:`GbrainClient` talks to it
exactly as to gbrain: headers, sessions and error results included.
"""
from __future__ import annotations

import contextlib
import json
from dataclasses import dataclass, field
from typing import Any, AsyncIterator

import httpx
from mcp.server.fastmcp import FastMCP
from mcp.server.transport_security import TransportSecuritySettings
from mcp.types import CallToolResult, TextContent

URL = "http://gbrain.test/mcp"


def _error(code: str, **extra: Any) -> CallToolResult:
    return CallToolResult(isError=True, content=[TextContent(type="text", text=json.dumps({"code": code, **extra}))])


@dataclass
class FakeGbrain:
    """State and recorded calls of the fake."""

    # phase -> number of batches until done
    batches: dict[str, int] = field(default_factory=lambda: {"sync": 3, "embed": 2, "extract": 1})
    # run_maintenance answers maintenance_busy this many times first
    busy: int = 0
    spent_per_batch: float = 0.1
    events: list[dict[str, Any]] = field(default_factory=list)
    plan_items: list[dict[str, Any]] = field(default_factory=list)
    calls: list[tuple[str, dict[str, Any]]] = field(default_factory=list)
    headers: list[dict[str, str]] = field(default_factory=list)
    client_ports: list[int] = field(default_factory=list)
    submitted: list[dict[str, Any]] = field(default_factory=list)
    idempotent: dict[str, Any] = field(default_factory=dict)
    # Bearer tokens accepted; empty = any.
    accepted_tokens: set[str] = field(default_factory=set)

    def add_event(self, type_: str, *, source_id: str = "src-1", payload: dict | None = None) -> dict[str, Any]:
        n = len(self.events) + 1
        event = {
            "id": f"ev-{n}", "cursor": f"c{n:04d}", "type": type_, "source_id": source_id,
            "payload": payload or {}, "idempotency_key": f"key-{n}", "created_at": "2026-12-17T00:00:00Z",
        }
        self.events.append(event)
        return event

    def build(self) -> FastMCP:
        mcp = FastMCP(
            "gbrain-fake", stateless_http=True, streamable_http_path="/mcp",
            transport_security=TransportSecuritySettings(enable_dns_rebinding_protection=False),
        )
        fake = self

        @mcp.tool(name="list_maintenance_phases")
        async def list_maintenance_phases() -> dict:
            fake.calls.append(("list_maintenance_phases", {}))
            return {"phases": [
                {"phase": p, "description": p, "kind": "inline", "needs_source": False, "spends_llm": False, "default_max_items": 100}
                for p in fake.batches
            ] + [{"phase": "synthesize", "description": "", "kind": "agentic", "needs_source": False, "spends_llm": True, "default_max_items": 10}]}

        @mcp.tool(name="run_maintenance")
        async def run_maintenance(
            phase: str, source_id: str | None = None, cursor: str | None = None, max_items: int | None = None,
            max_usd: float | None = None, dry_run: bool | None = None, idempotency_key: str | None = None,
        ) -> Any:
            args = {"phase": phase, "source_id": source_id, "cursor": cursor, "max_items": max_items,
                    "max_usd": max_usd, "dry_run": dry_run, "idempotency_key": idempotency_key}
            fake.calls.append(("run_maintenance", args))
            if fake.busy > 0:
                fake.busy -= 1
                return _error("maintenance_busy", retry_after_ms=10)
            if phase not in fake.batches:
                return _error("unknown_phase", fix="list_maintenance_phases")
            key = f"{idempotency_key}|{cursor}"
            if idempotency_key and key in fake.idempotent:
                return fake.idempotent[key]
            done_at = fake.batches[phase]
            n = int((cursor or "b0")[1:]) + 1
            result = {
                "phase": phase, "done": n >= done_at, "next_cursor": None if n >= done_at else f"b{n}",
                "stats": {"processed": 10, "written": 2, "skipped": 1, "errors": 0},
                "spent_usd": fake.spent_per_batch,
            }
            if idempotency_key:
                fake.idempotent[key] = result
            return result

        @mcp.tool(name="plan_maintenance")
        async def plan_maintenance(phase: str, source_id: str | None = None, max_items: int | None = None, cursor: str | None = None) -> dict:
            fake.calls.append(("plan_maintenance", {"phase": phase, "max_items": max_items}))
            items = fake.plan_items[: max_items or None]
            return {"phase": phase, "items": items, "next_cursor": None, "done": True}

        @mcp.tool(name="submit_maintenance_result")
        async def submit_maintenance_result(phase: str, item_id: str, result: Any, idempotency_key: str) -> dict:
            fake.calls.append(("submit_maintenance_result", {"phase": phase, "item_id": item_id, "idempotency_key": idempotency_key}))
            fake.submitted.append({"phase": phase, "item_id": item_id, "result": result, "idempotency_key": idempotency_key})
            return {"accepted": True, "written": [f"wiki/{item_id}"]}

        @mcp.tool(name="list_events")
        async def list_events(after: str | None = None, limit: int | None = None, types: list[str] | None = None) -> dict:
            fake.calls.append(("list_events", {"after": after, "limit": limit, "types": types}))
            rest = [e for e in fake.events if after is None or e["cursor"] > after]
            if types:
                rest = [e for e in rest if e["type"] in types]
            page = rest[: limit or 100]
            return {"events": page, "next_cursor": page[-1]["cursor"] if page else after}

        @mcp.tool(name="get_brain_health")
        async def get_brain_health() -> dict:
            fake.calls.append(("get_brain_health", {}))
            return {"ok": True}

        return mcp

    @contextlib.asynccontextmanager
    async def serve(self) -> AsyncIterator[httpx.AsyncBaseTransport]:
        """An httpx transport reaching this server; records request headers
        and refuses bearer tokens not in :attr:`accepted_tokens` with 401."""
        mcp = self.build()
        app = mcp.streamable_http_app()
        fake = self

        async def recording(scope, receive, send):  # type: ignore[no-untyped-def]
            if scope["type"] == "http":
                headers = {k.decode().lower(): v.decode() for k, v in scope.get("headers", [])}
                fake.headers.append(headers)
                if fake.accepted_tokens:
                    token = headers.get("authorization", "").removeprefix("Bearer ")
                    if token not in fake.accepted_tokens:
                        await send({"type": "http.response.start", "status": 401, "headers": []})
                        await send({"type": "http.response.body", "body": b""})
                        return
            await app(scope, receive, send)

        async with mcp.session_manager.run():
            yield httpx.ASGITransport(app=recording)

    @contextlib.asynccontextmanager
    async def serve_tcp(self) -> AsyncIterator[str]:
        """Like :meth:`serve`, over a real socket on 127.0.0.1: yields the MCP
        URL and records each request's client port in :attr:`client_ports`."""
        import asyncio
        import socket

        import uvicorn

        mcp = self.build()
        app = mcp.streamable_http_app()
        fake = self

        async def recording(scope, receive, send):  # type: ignore[no-untyped-def]
            if scope["type"] == "http":
                fake.headers.append({k.decode().lower(): v.decode() for k, v in scope.get("headers", [])})
                fake.client_ports.append(scope["client"][1])
            await app(scope, receive, send)

        sock = socket.socket()
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
        server = uvicorn.Server(uvicorn.Config(recording, log_level="warning", lifespan="off"))
        async with mcp.session_manager.run():
            task = asyncio.create_task(server.serve(sockets=[sock]))
            while not server.started:
                await asyncio.sleep(0.01)
            try:
                yield f"http://127.0.0.1:{port}/mcp"
            finally:
                server.should_exit = True
                await task
