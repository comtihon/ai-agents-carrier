"""Note the first real request: evidence that traffic is routed to this process.

The instance takeover (``app.application.instance_takeover``) claims only
once this happened while an older instance is alive, so a process that gets
no traffic never displaces the one that serves. Platform-agnostic: it works
the same on Cloud Run, Kubernetes and plain Docker.

What does not count:

- health and readiness probes (``probe_paths``, prefix match): the platform
  sends them before any traffic is routed;
- requests from a loopback address: carrier calls itself (e.g. its own
  ``/mcp/datasources`` endpoint at startup), which says nothing about routing.

Everything else counts, HTTP and websocket alike, authenticated or not: UI
polling, webhooks, API calls and runner reconnects all reach an instance only
once traffic is routed to it. Pure ASGI, observes only; it never touches the
request or the response.
"""
from __future__ import annotations

import ipaddress
from typing import Any, Iterable

from app.application.instance_takeover import TrafficSignal, get_traffic_signal

DEFAULT_PROBE_PATHS = ("/health", "/ready")


def _is_loopback(host: str | None) -> bool:
    if not host:
        return False
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


class TrafficSeenMiddleware:
    def __init__(
        self,
        app: Any,
        *,
        probe_paths: Iterable[str] = DEFAULT_PROBE_PATHS,
        signal: TrafficSignal | None = None,
    ) -> None:
        self.app = app
        self.probe_paths = tuple(p.rstrip("/") for p in probe_paths if p)
        self.signal = signal or get_traffic_signal()

    def _is_probe(self, path: str) -> bool:
        path = path.rstrip("/") or "/"
        return any(path == p or path.startswith(p + "/") for p in self.probe_paths)

    async def __call__(self, scope: dict, receive: Any, send: Any) -> None:
        if not self.signal.seen and scope.get("type") in ("http", "websocket"):
            path = scope.get("path") or "/"
            client = scope.get("client")
            if not self._is_probe(path) and not _is_loopback(client[0] if client else None):
                self.signal.mark(f"{scope['type']} {scope.get('method') or 'WS'} {path}")
        await self.app(scope, receive, send)


__all__ = ["DEFAULT_PROBE_PATHS", "TrafficSeenMiddleware"]
