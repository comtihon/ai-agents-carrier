"""One structured audit line per MCP tool call (management and datasources).

Dec 2026 incident follow-up: tool names were not logged per call, so the
attacker's management-MCP session had to be reconstructed from side effects.
Every ``tools/call`` now logs one line::

    mcp_audit {"server": "management", "tool": "create_workflow",
               "caller": "static_key", "outcome": "ok", "duration_ms": 12, ...}

Argument VALUES are never logged -- a definition, an auth block or a query can
carry a secret -- only the argument names.

``caller`` is ``user`` (a validated OAuth token; ``user_id``/``email``),
``grant`` (a spawned agent's datasource grant; ``run_id``/``agent_id``) or
``static_key`` (the endpoint's shared API key: nobody in particular).

``outcome`` is ``ok``, ``refused`` (the tool answered with a permission or
visibility refusal: shared cores report those as text, see
``app.application.management_tools.requires``) or ``error`` (the call raised).
"""
from __future__ import annotations

import json
import logging
import time
from typing import Any

from mcp.server.fastmcp import FastMCP

from app.infrastructure.auth.authorization import get_current_subject

logger = logging.getLogger("app.audit.mcp")

# Text the shared cores answer with when a caller is not allowed (see
# management_tools._refusal and the VisibilityError handling in ``requires``).
_REFUSAL_PREFIXES = ("Not permitted:", "Refused:", "Operation not granted")


def _caller() -> dict[str, Any]:
    # Imported lazily: datasources_server imports this module.
    from app.api.mcp.datasources_server import current_grant

    grant = current_grant()
    if grant is not None:
        return {"caller": "grant", "run_id": grant.run_id, "agent_id": grant.agent_id}
    subject = get_current_subject()
    if subject is not None and subject.id:
        return {
            "caller": "user",
            "user_id": subject.id,
            "email": subject.email,
            "team_id": subject.team_id,
        }
    return {"caller": "static_key"}


def _first_text(result: Any) -> str:
    blocks = result[0] if isinstance(result, tuple) else result
    if isinstance(blocks, (list, tuple)) and blocks:
        return str(getattr(blocks[0], "text", "") or "")
    return ""


def log_tool_call(
    server: str,
    tool: str,
    arguments: dict[str, Any] | None,
    outcome: str,
    started: float,
    error: str | None = None,
) -> None:
    record: dict[str, Any] = {
        "server": server,
        "tool": tool,
        **_caller(),
        "outcome": outcome,
        "duration_ms": int((time.monotonic() - started) * 1000),
        "arg_keys": sorted((arguments or {}).keys()),
    }
    if error:
        record["error"] = error
    logger.info("mcp_audit %s", json.dumps(record, default=str, sort_keys=True))


class AuditedFastMCP(FastMCP):
    """FastMCP that writes an audit line for every tool call."""

    audit_server = "mcp"

    async def call_tool(self, name: str, arguments: dict[str, Any]):  # type: ignore[override]
        started = time.monotonic()
        try:
            result = await self.dispatch_tool(name, arguments)
        except Exception as exc:
            outcome = "refused" if str(exc).startswith(_REFUSAL_PREFIXES) else "error"
            log_tool_call(self.audit_server, name, arguments, outcome, started, type(exc).__name__)
            raise
        outcome = "refused" if _first_text(result).startswith(_REFUSAL_PREFIXES) else "ok"
        log_tool_call(self.audit_server, name, arguments, outcome, started)
        return result

    async def dispatch_tool(self, name: str, arguments: dict[str, Any]):
        """Run the tool; subclasses gate calls here so refusals are audited too."""
        return await FastMCP.call_tool(self, name, arguments)
