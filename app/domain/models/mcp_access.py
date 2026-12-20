"""Per-agent and per-workflow access levels for brokered MCP servers.

An agent's ``mcp`` addon turns a server on with ``true`` (the integration's
full ceiling) or with a :class:`McpServerAccess` that narrows it: which tools
(fnmatch globs), which GitHub App permissions the minted installation token
carries, and whether the agent gets read-only git clone credentials.

A workflow can only narrow further, never widen:

* a static agent step: ``mcp_access: {<server>: <limit> | null}``;
* a ``dynamic`` step: ``mcp_access`` (every job of the step);
* an ``agent_pool`` entry: ``mcp_access`` (that agent's jobs, on top of the
  step's).

``null`` for a server denies it for that use.

The effective access is the intersection of every layer
(:func:`effective_access`): a tool must match a glob in every layer that lists
tools; a permission survives only if every layer that lists permissions lists
it, at the lowest level any of them gives; git credentials need every layer to
allow them and ``contents`` to be readable. The tool layers travel in the
agent's grant (``AgentGrant.mcp_layers``) and are enforced by the broker on
``tools/list`` and ``tools/call``; the permissions go into the installation
token itself, so GitHub rejects anything beyond them.

Pure rules, no I/O.
"""

from __future__ import annotations

import re
from typing import Any, Literal

from pydantic import BaseModel, Field, TypeAdapter, field_validator

PermissionLevel = Literal["read", "write"]
AccessPreset = Literal["full", "read_write", "read_only", "issues", "custom"]

_LEVEL_RANK: dict[str, int] = {"read": 1, "write": 2}
_PERMISSION_NAME = re.compile(r"^[a-z][a-z0-9_]*$")

# GitHub App permission names an access level may name. Used for the preset
# catalogue when the App's own permissions cannot be read, and as a hint for
# the UI; any lower-case snake_case name is accepted on save (GitHub adds new
# ones), and GitHub itself refuses a name it does not know when it mints.
GITHUB_APP_PERMISSION_NAMES: tuple[str, ...] = (
    "actions",
    "checks",
    "contents",
    "deployments",
    "issues",
    "metadata",
    "pull_requests",
    "statuses",
    "workflows",
)


def _check_permissions(value: dict[str, str] | None) -> dict[str, str] | None:
    if value is None:
        return None
    for name in value:
        if not _PERMISSION_NAME.match(name):
            raise ValueError(
                f"unknown GitHub App permission name '{name}' (expected e.g. contents, issues, pull_requests)"
            )
    return value


class McpAccessLimit(BaseModel):
    """How far one layer narrows a brokered MCP server.

    ``None`` fields add no limit (the layer below decides).
    """

    # UI hint only: which preset the author picked. The backend uses the
    # fields below, never the name.
    preset: AccessPreset = "custom"
    # fnmatch globs; None = no extra limit (the integration's ceiling).
    tools: list[str] | None = None
    # GitHub App permission → level. None = everything the App has. Only
    # meaningful for ``auth: github_app`` servers.
    permissions: dict[str, PermissionLevel] | None = None
    # Read-only git clone credentials (still needs contents >= read).
    git_read: bool = True

    @field_validator("permissions")
    @classmethod
    def _permission_names(cls, v: dict[str, str] | None) -> dict[str, str] | None:
        return _check_permissions(v)

    @field_validator("tools")
    @classmethod
    def _tool_globs(cls, v: list[str] | None) -> list[str] | None:
        if v is None:
            return None
        return [str(t).strip() for t in v if str(t).strip()]


class McpServerAccess(McpAccessLimit):
    """An agent's ``mcp`` addon entry for one server (instead of ``true``)."""

    enabled: bool = True


McpAccessMap = dict[str, McpAccessLimit | None]
_ACCESS_MAP = TypeAdapter(McpAccessMap)


def parse_mcp_access(value: Any) -> dict[str, McpAccessLimit | None]:
    """A step's / pool entry's ``mcp_access`` (raises ``ValidationError``)."""
    if not value:
        return {}
    return dict(_ACCESS_MAP.validate_python(value))


# ── intersection ──────────────────────────────────────────────────────────


def intersect_permissions(
    a: dict[str, str] | None, b: dict[str, str] | None
) -> dict[str, str] | None:
    """Per key the lower level; a key one dict lacks is dropped; None = no limit."""
    if a is None:
        return None if b is None else dict(b)
    if b is None:
        return dict(a)
    out: dict[str, str] = {}
    for key, level in a.items():
        other = b.get(key)
        if other is None:
            continue
        out[key] = level if _LEVEL_RANK.get(level, 0) <= _LEVEL_RANK.get(other, 0) else other
    return out


class EffectiveAccess(BaseModel):
    """What one agent may do on one server in one step."""

    # Tool glob layers beyond the integration's ceiling; every one must match.
    tool_layers: list[list[str]] = Field(default_factory=list)
    permissions: dict[str, str] | None = None
    git_read: bool = True
    # False: the server is not handed to the agent at all.
    granted: bool = True
    reason: str = ""

    def contents_readable(self) -> bool:
        return self.permissions is None or self.permissions.get("contents") in ("read", "write")


def effective_access(layers: list[McpAccessLimit | None]) -> EffectiveAccess:
    """Intersect *layers* (agent addon, step, pool entry; ``None`` = deny).

    The integration's own ceiling (``allowed_tools``, ``git_read``) is applied
    by the caller, which knows the integration.
    """
    eff = EffectiveAccess()
    for layer in layers:
        if layer is None:
            return EffectiveAccess(granted=False, git_read=False, reason="denied for this use")
        if layer.tools is not None:
            eff.tool_layers.append(list(layer.tools))
        if layer.permissions is not None:
            eff.permissions = intersect_permissions(eff.permissions, dict(layer.permissions))
        eff.git_read = eff.git_read and layer.git_read
    if eff.permissions is not None and not eff.permissions:
        return EffectiveAccess(granted=False, git_read=False, reason="no GitHub permission left")
    if any(not tools for tools in eff.tool_layers):
        return EffectiveAccess(granted=False, git_read=False, reason="no tool left")
    if not eff.contents_readable():
        eff.git_read = False
    return eff


# ── preset catalogue ──────────────────────────────────────────────────────

READ_ONLY_TOOLS: list[str] = ["get_*", "list_*", "search_*", "*_read"]
ISSUES_TOOLS: list[str] = [
    "get_issue*", "list_issue*", "search_issues", "add_issue_comment",
    "create_issue", "update_issue", "get_me",
]
_READ_WRITE_PERMISSIONS: dict[str, str] = {
    "contents": "write", "pull_requests": "write", "issues": "write",
    "checks": "read", "statuses": "read", "actions": "read", "metadata": "read",
}
_READ_ONLY_PERMISSIONS: dict[str, str] = {
    "contents": "read", "pull_requests": "read", "issues": "read",
    "checks": "read", "statuses": "read", "actions": "read", "metadata": "read",
}
_ISSUES_PERMISSIONS: dict[str, str] = {"issues": "write", "metadata": "read"}


def github_presets(ceiling: list[str] | None) -> dict[str, dict[str, Any]]:
    """The access presets the UI offers for a GitHub App server."""
    return {
        "full": {"tools": None, "permissions": None, "git_read": True},
        "read_write": {
            "tools": list(ceiling) if ceiling is not None else None,
            "permissions": dict(_READ_WRITE_PERMISSIONS), "git_read": True,
        },
        "read_only": {"tools": list(READ_ONLY_TOOLS), "permissions": dict(_READ_ONLY_PERMISSIONS), "git_read": True},
        "issues": {"tools": list(ISSUES_TOOLS), "permissions": dict(_ISSUES_PERMISSIONS), "git_read": False},
    }


# ── validation ────────────────────────────────────────────────────────────

_AGENT_STEP_TYPES = ("langgraph-agent", "claude-agent")


def validate_mcp_access_steps(steps: Any) -> list[str]:
    """Problems with the ``mcp_access`` of every static agent step (empty = fine).

    ``dynamic`` steps validate theirs through ``DynamicConfig``.
    """
    from pydantic import ValidationError

    errors: list[str] = []
    if not isinstance(steps, list):
        return errors
    for step in steps:
        if not isinstance(step, dict) or step.get("type") not in _AGENT_STEP_TYPES:
            continue
        value = step.get("mcp_access")
        if value is None:
            continue
        sid = step.get("id", "?")
        if not isinstance(value, dict):
            errors.append(f"step '{sid}': mcp_access must be a mapping of server name to access level")
            continue
        try:
            parse_mcp_access(value)
        except ValidationError as exc:
            for err in exc.errors():
                loc = ".".join(str(p) for p in err.get("loc", ()))
                errors.append(f"step '{sid}': mcp_access.{loc}: {err.get('msg')}")
    return errors
