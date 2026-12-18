"""The built-in default agent: a general-purpose role with no runtime of its own.

Every carrier has it (``carrier-default``), seeded at startup and kept as the
code says: it cannot be edited, shared or deleted through the API. It names no
provider and no model, so it runs wherever it is placed:

- a step or pool entry that picks a runtime for it runs it there;
- a dynamic step offers it to the dispatcher as the lowest-priority agent, used
  only when no agent of the pool fits a job, and places it on the workflow
  owner's runtime (:func:`owner_runtime`): one of their machines that is online,
  else one of their runtime pools with a member online, else carrier itself
  (``local``, on carrier's configured LLM).

A run records no user who started it, so "owner" is the workflow's owner. A
workflow without one (an integration's default workflow, one created without
auth) runs the default agent inside carrier.
"""

from __future__ import annotations

import logging
from typing import Any

from app.domain.models.agent_definition import AgentDefinition

logger = logging.getLogger(__name__)

DEFAULT_AGENT_ID = "carrier-default"

_SYSTEM_PROMPT = """\
You are a general-purpose agent. You get one task at a time: do it fully and \
carefully with the tools you have, check your own work, and report what you \
did and what you found. If the task cannot be done with what you have, say \
exactly what is missing instead of guessing. Never invent results, and never \
write secrets, credentials or personal data anywhere they were not already.
"""


def build_default_agent() -> AgentDefinition:
    """The built-in agent as carrier defines it (what startup writes)."""
    return AgentDefinition(
        id=DEFAULT_AGENT_ID,
        name="Default agent",
        description=(
            "Built-in general-purpose agent, not tied to a provider or model. "
            "Used when no other agent fits a job; runs on the workflow owner's runtime."
        ),
        default_runtime="local",
        agent_input={"system_prompt": _SYSTEM_PROMPT},
        builtin=True,
        visibility="public",
        owner_id=None,
    )


def is_builtin(agent: Any) -> bool:
    return bool(getattr(agent, "builtin", False))


async def ensure_default_agent(agent_backend: Any) -> None:
    """Create the built-in agent, or put it back as the code defines it."""
    from app.application.visibility import unwrap

    if agent_backend is None:
        return
    inner = unwrap(agent_backend)
    wanted = build_default_agent()
    existing = await inner.get(DEFAULT_AGENT_ID)
    if existing is None:
        await inner.create(wanted)
        logger.info("built-in agent '%s' created", DEFAULT_AGENT_ID)
        return
    keep = {"created_at": existing.created_at, "max_concurrency": existing.max_concurrency}
    current = existing.model_dump(exclude={"created_at", "updated_at", "grants", "granted_access"})
    target = wanted.model_dump(exclude={"created_at", "updated_at", "grants", "granted_access"})
    target["max_concurrency"] = existing.max_concurrency
    if current != target:
        await inner.update(DEFAULT_AGENT_ID, wanted.model_copy(update=keep))
        logger.info("built-in agent '%s' restored to its built-in definition", DEFAULT_AGENT_ID)


async def owner_runtime(owner_id: str | None, *, hub: Any, agent_backend: Any = None) -> dict[str, Any] | None:
    """Where the default agent runs for a workflow owned by *owner_id*.

    A runtime selection (``app.domain.models.agent_usage``): the owner's first
    online machine (with its default ACP agent), else the owner's first runtime
    pool with a member online, else None (the agent's own runtime: carrier).
    """
    if not owner_id or hub is None or getattr(hub, "backend", None) is None:
        return None
    try:
        runners = await hub.backend.list_runners()
    except Exception:
        logger.exception("default agent: could not list runners for owner %s", owner_id)
        return None
    for runner in sorted(runners, key=lambda r: r.id):
        if runner.owner_id != owner_id or not hub.is_online(runner.id):
            continue
        agent = runner.default_agent or (runner.agents[0] if runner.agents else None)
        if agent:
            return {"kind": "runner", "runner_id": runner.id, "acp_agent": agent}
    pool_backend = getattr(hub, "pool_backend", None)
    if pool_backend is None or agent_backend is None:
        return None
    from app.application.runtime_pools import member_status

    try:
        pools = await pool_backend.list()
    except Exception:
        logger.exception("default agent: could not list runtime pools for owner %s", owner_id)
        return None
    for pool in sorted(pools, key=lambda p: p.id):
        if pool.owner_id != owner_id:
            continue
        for member_id in pool.member_ids():
            status = await member_status(member_id, agent_backend=agent_backend, hub=hub)
            if status.online:
                return {"kind": "pool", "pool_id": pool.id}
    return None
