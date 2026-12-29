"""The MCP access-level catalogue the UI offers (``GET /integrations/mcp/access-presets``).

Per MCP integration an agent may be granted: its auth, the operator's tool
ceiling and the access presets (for GitHub App servers: full, read/write,
read-only, issues; see ``app.domain.models.mcp_access``). Plus the GitHub App
permission names a custom level may use — the installation's own when GitHub
can be asked, else a static list. Never a URL, key or token.
"""
from __future__ import annotations

import logging
from typing import Any, get_args

from app.core.config import BRAIN_MCP_NAME, DATASOURCES_MCP_NAME
from app.domain.models.mcp_access import (
    GITHUB_APP_PERMISSION_NAMES,
    AccessPreset,
    PermissionLevel,
    github_presets,
)

logger = logging.getLogger(__name__)


async def _github_app_permissions(settings: Any) -> dict[str, Any]:
    permissions: dict[str, str] | None = None
    try:
        from app.infrastructure.integrations.github_app import github_app_tokens

        source = github_app_tokens(settings)
        if await source.tokens_configured():
            fetch = getattr(source, "installation_permissions", None)
            if fetch is not None:
                permissions = await fetch()
    except Exception as exc:  # noqa: BLE001 - the static list is a fine answer
        logger.info("mcp access catalogue: App permissions unavailable (%s)", type(exc).__name__)
        permissions = None
    if permissions:
        return {"source": "installation", "permissions": dict(sorted(permissions.items())),
                "names": sorted(permissions)}
    return {"source": "static", "permissions": None, "names": list(GITHUB_APP_PERMISSION_NAMES)}


async def access_catalogue(settings: Any) -> dict[str, Any]:
    integrations: list[dict[str, Any]] = []
    has_github_app = False
    for intg in settings.all_mcp_integrations():
        if intg.name in (DATASOURCES_MCP_NAME, BRAIN_MCP_NAME):
            continue
        ceiling = list(intg.allowed_tools) if intg.allowed_tools is not None else None
        github = intg.auth == "github_app"
        has_github_app = has_github_app or github
        presets = github_presets(ceiling) if github else {
            "full": {"tools": None, "permissions": None, "git_read": False},
        }
        integrations.append({
            "name": intg.name,
            "enabled": intg.enabled,
            "auth": intg.auth,
            "transport": intg.transport,
            # Only a brokered server can be narrowed (carrier sees its calls).
            "brokered": intg.brokered(),
            "allowed_tools": ceiling,
            "git_read": intg.git_read_enabled(),
            "presets": presets,
        })
    return {
        "integrations": integrations,
        "preset_names": list(get_args(AccessPreset)),
        "permission_levels": list(get_args(PermissionLevel)),
        "github_app_permissions": await _github_app_permissions(settings) if has_github_app else None,
    }
