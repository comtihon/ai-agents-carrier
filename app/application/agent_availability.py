"""Is an agent out of quota right now? (for the trigger reconciler)

The reconciler must not start a workflow whose agents are waiting out a usage
limit: the run would only park as well, and a limited subscription would be
drained by every retry. :class:`AgentAvailability` answers "limited until
when" for one agent; :func:`workflow_blocked_until` applies it to the agents
a workflow's steps use.

:class:`RunStateAgentAvailability` reads what the usage-limit handling
(app.infrastructure.orchestration.usage_limits) records:

* ``GraphRun.pause`` of running runs (a static agent step waiting, ``agent_id``
  and ``resume_at``);
* ``DynamicRunState.limited`` of running runs' dynamic steps (``agent:<id>``,
  ``runner:<id>:<agent>``, ``pool:<id>`` → blocked until);
* the ACP in-session park ``_quota_wait_<step>`` in a running run's state;
* the runner hub's per-agent limits (``Runner.limits``), for runner agents.
"""
from __future__ import annotations

import logging
from datetime import datetime, timedelta, timezone
from typing import Any, Protocol

logger = logging.getLogger(__name__)

# A park whose reset time is not known yet counts as limited for this long.
UNKNOWN_RESET_HOLD = timedelta(minutes=30)


class AgentAvailability(Protocol):
    async def is_limited(self, agent_id: str) -> datetime | None:
        """When *agent_id*'s usage limit ends, or None when it is available."""


class AlwaysAvailable:
    """No usage-limit knowledge: every agent is available."""

    async def is_limited(self, agent_id: str) -> datetime | None:
        return None


def _now() -> datetime:
    return datetime.now(timezone.utc)


def _as_dt(value: Any) -> datetime | None:
    if isinstance(value, datetime):
        return value if value.tzinfo else value.replace(tzinfo=timezone.utc)
    if isinstance(value, str) and value:
        try:
            parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
        except ValueError:
            return None
        return parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)
    return None


def limits_from_runs(entries: list[dict[str, Any]], now: datetime) -> dict[str, datetime]:
    """``{"agent:<id>" | "runner:..." | "pool:...": until}`` from
    ``running_usage_limits()`` entries; only limits still in force."""
    out: dict[str, datetime] = {}

    def put(key: str, until: datetime | None) -> None:
        if until is None or until <= now:
            return
        if key not in out or out[key] < until:
            out[key] = until

    for entry in entries:
        pause = entry.get("pause") or {}
        if isinstance(pause, dict) and pause.get("agent_id"):
            put(f"agent:{pause['agent_id']}", _as_dt(pause.get("resume_at")))
        for limited in entry.get("limited") or []:
            for key, until in (limited or {}).items():
                put(str(key), _as_dt(until))
        for park in entry.get("quota") or []:
            if not park.get("agent_id"):
                continue
            until = _as_dt(park.get("resume_at"))
            if until is None:
                since = _as_dt(park.get("since")) or now
                until = max(since + UNKNOWN_RESET_HOLD, now + timedelta(seconds=1))
            put(f"agent:{park['agent_id']}", until)
    return out


class RunStateAgentAvailability:
    """Availability from running runs' usage-limit records and the runner hub.

    The running runs are read once per :meth:`snapshot` (one aggregation),
    so a reconcile pass costs one query, not one per agent.
    """

    def __init__(self, run_repository: Any, agent_backend: Any, runner_hub: Any = None) -> None:
        self._runs = run_repository
        self._agents = agent_backend
        self._hub = runner_hub
        self._limits: dict[str, datetime] | None = None

    async def snapshot(self) -> None:
        """Re-read the running runs (the reconciler calls this once per pass)."""
        reader = getattr(self._runs, "running_usage_limits", None)
        entries: list[dict[str, Any]] = []
        if reader is not None:
            try:
                entries = await reader()
            except Exception:  # noqa: BLE001 - unknown means available; the run would park anyway
                logger.warning("reading running runs' usage limits failed", exc_info=True)
        self._limits = limits_from_runs(entries, _now())

    async def is_limited(self, agent_id: str) -> datetime | None:
        if self._limits is None:
            await self.snapshot()
        limits = self._limits or {}
        found = [limits.get(f"agent:{agent_id}")]
        agent_def = None
        if self._agents is not None:
            try:
                agent_def = await self._agents.get(agent_id)
            except Exception:  # noqa: BLE001
                agent_def = None
        if agent_def is not None:
            from app.infrastructure.orchestration.usage_limits import runtime_key

            key = runtime_key(agent_def)
            if key:
                found.append(limits.get(key))
            found.append(await self._runner_limit(agent_def))
        until = [u for u in found if u is not None]
        return max(until) if until else None

    async def _runner_limit(self, agent_def: Any) -> datetime | None:
        if self._hub is None or getattr(agent_def, "default_runtime", None) != "runner":
            return None
        runner_id = getattr(agent_def, "runner_id", None)
        if not runner_id:
            return None
        try:
            agent = getattr(agent_def, "acp_agent", None)
            if not agent and getattr(self._hub, "backend", None) is not None:
                runner = await self._hub.backend.get_runner(runner_id)
                agent = getattr(runner, "default_agent", None) if runner else None
            if not agent:
                return None
            limit = await self._hub.active_limit(runner_id, agent)
        except Exception:  # noqa: BLE001
            logger.debug("reading runner %s limits failed", runner_id, exc_info=True)
            return None
        if limit is None:
            return None
        return _as_dt(limit.until) or _now() + UNKNOWN_RESET_HOLD


def workflow_agents(steps: list[dict[str, Any]]) -> tuple[set[str], list[set[str]]]:
    """The agents a workflow's steps run: ``(static agents, dynamic pools)``."""
    static: set[str] = set()
    pools: list[set[str]] = []
    for step in steps or []:
        if step.get("type") in ("langgraph-agent", "claude-agent") and step.get("agent_id"):
            static.add(str(step["agent_id"]))
        elif step.get("type") == "dynamic":
            try:
                from app.domain.models.dynamic import DynamicConfig

                pool = {e.agent_id for e in DynamicConfig.from_step(step).agent_pool}
            except Exception:  # noqa: BLE001 - an invalid step fails at run time, not here
                pool = set()
            if pool:
                pools.append(pool)
    return static, pools


async def workflow_blocked_until(availability: AgentAvailability, steps: list[dict[str, Any]]) -> tuple[datetime, str] | None:
    """``(until, agent)`` when the workflow cannot make progress now: one of
    its static agent steps' agents is limited, or every agent of a dynamic
    step's pool is. None when it can run."""
    static, pools = workflow_agents(steps)
    for agent_id in sorted(static):
        until = await availability.is_limited(agent_id)
        if until is not None:
            return until, agent_id
    for pool in pools:
        limited = [(await availability.is_limited(a), a) for a in sorted(pool)]
        if limited and all(u is not None for u, _ in limited):
            until, agent = min((u, a) for u, a in limited if u is not None)
            return until, agent
    return None
