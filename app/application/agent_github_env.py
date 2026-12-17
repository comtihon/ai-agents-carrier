"""GitHub App installation tokens as agent tool env vars.

An ``AGENT_TOOLS`` env entry may read ``{"github_app": true}`` (optionally with
``"permissions": {"contents": "write", ...}``) instead of ``from_config``. The
agent then gets a GitHub App installation token rather than a long-lived
personal access token:

* ``_build_agent_config`` (synchronous) leaves such variables out of the tool's
  ``env`` and lists them under ``agent_config[PENDING_KEY]``;
* :func:`materialize_github_app_env` (async, right after) mints one token per
  distinct permission set, narrowed to the step's ``github_repositories`` when
  it lists any, fills the variables in and removes ``PENDING_KEY``.

Tokens are valid for one hour from agent start and are not refreshed: a step
that runs longer loses GitHub access through this variable after an hour.
Failures never fail the step: no usable GitHub App or a refused mint log a
warning and leave the variable unset.

The App is the GitHub integration's effective one (UI settings, e.g. from the
one-click manifest flow, over ``GITHUB_APP_*``); the installation is the
connected one that owns the step's ``owner/name`` repositories
(``GitHubIntegration.select_installation``).
"""
from __future__ import annotations

import json
import logging
from typing import Any

logger = logging.getLogger(__name__)

PENDING_KEY = "_github_app_env"


def pending_entry(tool: str, env_name: str, permissions: dict[str, str] | None) -> dict[str, Any]:
    return {"tool": tool, "env": env_name, "permissions": dict(permissions or {}) or None}


def step_repositories(step: dict[str, Any] | None) -> list[str] | None:
    """The step's ``github_repositories`` (``owner/name`` or ``name``), or None."""
    repos = (step or {}).get("github_repositories")
    if not isinstance(repos, list):
        return None
    cleaned = [str(r).strip() for r in repos if str(r).strip()]
    return cleaned or None


def _register_with_masker(value: str) -> None:
    from app.core.secrets import _register_with_masker as register

    register(value)


async def materialize_github_app_env(
    agent_config: dict[str, Any],
    *,
    settings: Any,
    step: dict[str, Any] | None,
    agent_id: str = "",
) -> dict[str, Any]:
    """Fill pending ``github_app`` tool env vars with installation tokens.

    Returns a copy of ``agent_config`` without ``PENDING_KEY``; the input is
    not modified.
    """
    pending = agent_config.get(PENDING_KEY)
    config = {k: v for k, v in agent_config.items() if k != PENDING_KEY}
    if not pending:
        return config

    from app.infrastructure.integrations.github_app import github_app_tokens

    names = ", ".join(sorted({f"{p['tool']}.{p['env']}" for p in pending}))
    provider = github_app_tokens(settings)
    if not await provider.tokens_configured():
        logger.warning(
            "agent '%s': tool env %s uses github_app but no GitHub App is usable (configure the "
            "GitHub integration and connect an installation, or set GITHUB_APP_ID, "
            "GITHUB_APP_INSTALLATION_ID and GITHUB_APP_KMS_KEY_VERSION) — skipped",
            agent_id, names,
        )
        return config

    repositories = step_repositories(step)
    tokens: dict[str, str | None] = {}
    tools = [dict(t) for t in config.get("tools") or []]
    by_name = {t.get("name"): t for t in tools}
    for item in pending:
        permissions = item.get("permissions") or None
        key = json.dumps(permissions or {}, sort_keys=True)
        if key not in tokens:
            try:
                token = await provider.installation_token(
                    repositories=repositories, permissions=permissions,
                )
            except Exception as exc:  # noqa: BLE001 - never fail the step over this
                logger.warning(
                    "agent '%s': could not mint a GitHub App token for tool env %s (%s) — skipped",
                    agent_id, names, type(exc).__name__,
                )
                token = None
            if token:
                _register_with_masker(token)
            tokens[key] = token
        token = tokens[key]
        tool = by_name.get(item.get("tool"))
        if token and tool is not None:
            tool["env"] = {**(tool.get("env") or {}), item["env"]: token}
    config["tools"] = tools
    if not any(tokens.values()):
        return config
    logger.info(
        "agent '%s': GitHub App token(s) for tool env %s (repositories=%s)",
        agent_id, names, ",".join(repositories) if repositories else "all",
    )
    return config
