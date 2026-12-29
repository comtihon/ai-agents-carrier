"""Hand agents a run-bound grant instead of credentials (``MCP_BROKER_ENABLED``).

``_build_agent_config`` (synchronous) writes placeholders where a credential
used to go — the proxy URL base and the grant itself — and records what the
grant must allow under ``agent_config["_broker"]``. Once the runtime knows who
will run the step (which pod, which runner), :func:`materialize_grant` mints
the grant (KMS signing is async) bound to that identity and fills the
placeholders in.
"""
from __future__ import annotations

import copy
import logging
from typing import Any

from app.core.config import BRAIN_MCP_NAME, DATASOURCES_MCP_NAME

logger = logging.getLogger(__name__)

GRANT_PLACEHOLDER = "__CARRIER_AGENT_GRANT__"
BASE_PLACEHOLDER = "__CARRIER_BROKER_BASE__"
BROKER_KEY = "_broker"


def broker_active(settings: Any) -> bool:
    return bool(
        getattr(settings, "mcp_broker_enabled", False)
        and (getattr(settings, "agent_grant_kms_key_version", None)
             or getattr(settings, "agent_grant_signing_key", None))
    )


def proxy_entry(intg: Any, *, git_credentials: bool = False) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "name": intg.name,
        "transport": "streamable_http",
        "env": {},
        "url": f"{BASE_PLACEHOLDER}/mcp/proxy/{intg.name}",
        "api_key": GRANT_PLACEHOLDER,
        "brokered": True,
    }
    if git_credentials:
        # For the runtime (acp-web-proxy): this grant also fetches read-only
        # git credentials at <url>/git-credentials, for a git credential helper.
        entry["git_credentials"] = {"host": "github.com"}
    return entry


def llm_broker_env(llm_intg: Any) -> dict[str, str]:
    """Env an agent's LLM SDK needs to go through carrier's LLM proxy."""
    url = f"{BASE_PLACEHOLDER}/llm-proxy/{llm_intg.name}"
    env = {llm_intg.resolved_api_key_env(): GRANT_PLACEHOLDER}
    if llm_intg.resolved_api_style() == "anthropic":
        env["ANTHROPIC_BASE_URL"] = url
        env.setdefault("ANTHROPIC_API_KEY", GRANT_PLACEHOLDER)
    else:
        env[f"{llm_intg.name.upper().replace('-', '_')}_BASE_URL"] = url
        if llm_intg.name.lower() == "openai":
            env["OPENAI_BASE_URL"] = url
    return env


def _fill(value: Any, grant: str, base: str) -> Any:
    if isinstance(value, str):
        return value.replace(GRANT_PLACEHOLDER, grant).replace(BASE_PLACEHOLDER, base)
    if isinstance(value, list):
        return [_fill(v, grant, base) for v in value]
    if isinstance(value, dict):
        return {k: _fill(v, grant, base) for k, v in value.items()}
    return value


def is_grant_entry(entry: dict[str, Any]) -> bool:
    """An MCP entry whose credential is a carrier-minted, scoped grant."""
    return bool(entry.get("brokered")) or entry.get("name") in (DATASOURCES_MCP_NAME, BRAIN_MCP_NAME)


def strip_raw_credentials(servers: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], list[str]]:
    """Drop MCP entries that would hand a machine outside carrier a raw token."""
    kept, dropped = [], []
    for s in servers or []:
        if s.get("api_key") and not is_grant_entry(s):
            dropped.append(str(s.get("name")))
            continue
        kept.append(s)
    return kept, dropped


async def materialize_grant(
    agent_config: dict[str, Any],
    *,
    settings: Any,
    agent_id: str,
    run_id: str,
    scope: str,
    workflow_id: str | None,
    base_url: str,
    cnf: dict[str, Any] | None,
) -> dict[str, Any]:
    """Return *agent_config* with a minted grant in place of the placeholders.

    Without a ``_broker`` spec the config is returned unchanged (broker off).
    If minting fails, every brokered entry and proxied credential is removed
    rather than sent with a placeholder.
    """
    spec = agent_config.get(BROKER_KEY)
    if not spec:
        return agent_config
    config = {k: v for k, v in agent_config.items() if k != BROKER_KEY}
    from app.infrastructure.auth.agent_grant import AgentGrant, GrantError, mint_agent_grant

    grant = AgentGrant(
        run_id=run_id or "", scope=scope or "", agent_id=agent_id, workflow_id=workflow_id or "",
        mcp=spec.get("mcp") or {}, mcp_layers=spec.get("mcp_layers") or {},
        mcp_opts=spec.get("mcp_opts") or {}, llm=spec.get("llm") or {},
        cnf=cnf or {},
    )
    try:
        token = await mint_agent_grant(grant, settings)
    except (GrantError, Exception) as exc:  # noqa: BLE001
        logger.error("agent '%s' (run '%s'): could not mint the broker grant (%s); "
                     "brokered MCP servers and LLM access withheld", agent_id, run_id, type(exc).__name__)
        config["mcp_servers"] = [s for s in config.get("mcp_servers") or [] if not s.get("brokered")]
        config["credentials"] = {
            k: v for k, v in (config.get("credentials") or {}).items()
            if GRANT_PLACEHOLDER not in str(v) and BASE_PLACEHOLDER not in str(v)
        }
        return config
    base = base_url.rstrip("/")
    for key in ("mcp_servers", "credentials", "llm_proxy"):
        if key in config:
            config[key] = _fill(copy.deepcopy(config[key]), token, base)
    logger.info(
        "agent '%s' (run '%s', scope '%s'): broker grant %s for MCP %s, LLM %s, bound to %s",
        agent_id, run_id, scope, grant.jti[:12], sorted(grant.mcp), sorted(grant.llm),
        (cnf or {}).get("kind") or "nothing",
    )
    return config


def bind_agent_grants(agent_config: dict[str, Any], *, settings: Any, cnf: dict[str, Any] | None) -> dict[str, Any]:
    """Return *agent_config* with its scoped grants bound to *cnf*.

    The shared memory (``/mcp/brain``) and data sources (``/mcp/datasources``)
    grants are minted while the agent config is built, before it is known which
    pod or runner will run the step. Once it is, each is re-signed with the same
    ``cnf`` a broker grant gets, so those endpoints can check the caller like
    the broker does. Expiry and scope are kept. A grant that cannot be re-bound
    is withheld rather than handed over unbound. Without a binding, or without
    such entries, the config is returned unchanged.
    """
    if not cnf:
        return agent_config
    servers = agent_config.get("mcp_servers") or []
    if not any(s.get("name") in _BINDERS and s.get("api_key") for s in servers):
        return agent_config
    out = []
    for s in servers:
        binder = _BINDERS.get(s.get("name"))
        token = s.get("api_key") or ""
        if binder is not None and token:
            bound, run_id = binder(token, settings, cnf)
            if bound is None and run_id is not None:
                logger.error("run '%s': could not bind the %s grant; %s withheld", run_id or "-", s.get("name"), s.get("name"))
                continue
            if bound is not None:
                s = {**s, "api_key": bound}
        out.append(s)
    return {**agent_config, "mcp_servers": out}


def _bind_brain(token: str, settings: Any, cnf: dict[str, Any]) -> tuple[str | None, str | None]:
    """(bound token, run id); (None, None) when *token* is not a brain grant."""
    from app.infrastructure.auth.brain_grant import looks_like_brain_grant, mint_brain_grant, verify_brain_grant

    if not looks_like_brain_grant(token):
        return None, None
    key = settings.resolved_brain_grant_signing_key()
    grant = verify_brain_grant(token, key)
    if grant is None:
        return None, ""
    return mint_brain_grant(grant.model_copy(update={"cnf": dict(cnf)}), key), grant.run_id


def _bind_datasources(token: str, settings: Any, cnf: dict[str, Any]) -> tuple[str | None, str | None]:
    """(bound token, run id); (None, None) when *token* is not a data source grant."""
    from app.infrastructure.auth.datasource_grant import looks_like_grant, mint_grant, verify_grant

    if not looks_like_grant(token):
        return None, None
    key = settings.resolved_datasource_grant_signing_key()
    grant = verify_grant(token, key)
    if grant is None:
        return None, ""
    return mint_grant(grant.model_copy(update={"cnf": dict(cnf)}), key), grant.run_id


_BINDERS = {BRAIN_MCP_NAME: _bind_brain, DATASOURCES_MCP_NAME: _bind_datasources}


def attach_callback_grant(
    agent_config: dict[str, Any], *, settings: Any, run_id: str, step_id: str, scope: str,
    agent_id: str, cnf: dict[str, Any] | None,
) -> dict[str, Any]:
    """Return *agent_config* with a ``callback_grant`` for this step's callbacks.

    HTTP-protocol agent servers present it on ``/runs/{run_id}/agent/*``
    (app.infrastructure.auth.callback_grant). It is bound to *cnf* like the
    other grants, so those routes can check the caller. Without a signing key
    the config is returned unchanged and the agent calls back as before.
    """
    from app.infrastructure.auth.callback_grant import CallbackGrant, mint_callback_grant

    resolve = getattr(settings, "resolved_callback_grant_signing_key", None)
    key = resolve() if callable(resolve) else None
    if not isinstance(key, str) or not key.strip():
        return agent_config
    ttl = getattr(settings, "callback_grant_ttl_seconds", None)
    token = mint_callback_grant(
        CallbackGrant(run_id=run_id, step_id=step_id, scope=scope, agent_id=agent_id, cnf=dict(cnf or {})),
        key,
        ttl_seconds=ttl if isinstance(ttl, int) and ttl > 0 else None,
    )
    if token is None:
        return agent_config
    return {**agent_config, "callback_grant": token}

# Kept for callers written before data source grants were bound too.
bind_brain_grant = bind_agent_grants


def pod_binding(settings: Any, namespace: str, release: str) -> dict[str, Any]:
    return {"kind": "pod", "namespace": namespace, "release": release}


def runner_binding(runner: Any) -> dict[str, Any]:
    thumb = getattr(runner, "device_key_thumbprint", None) or ""
    return {"kind": "runner", "runners": {runner.id: thumb} if thumb else {}}
