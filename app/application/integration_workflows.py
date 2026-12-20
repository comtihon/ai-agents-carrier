"""Integration workflows: integration-only step types and default workflow packs.

Generic over integrations: gbrain and Sentry (GitHub can follow).
What each integration contributes is an :class:`IntegrationSpec`:

* the step types only that integration provides (gbrain: ``gbrain_events``,
  ``gbrain_maintenance``, ``gbrain_call``, ``gbrain_next_item``; Sentry: none,
  its ``sentry_trigger`` / ``sentry`` steps are built in). They are in
  the step-type catalogue only while the caller's team has the integration
  active, and a workflow using them can only be saved then — by someone who
  may modify the integration. Such a workflow is stamped
  ``integration: <name>``, which makes it (and every copy of it) visible to
  integration admins only (app.application.visibility).
* its *pack*: ``<INTEGRATION_PACKS_PATH>/<integration>/*.yaml``, one default
  workflow per file (``default_key``, ``pack_version`` plus an ordinary
  workflow definition), and ``agents/*.yaml`` for the agents they use. The
  pack is seeded once per (integration, brain scope) the first time the
  integration becomes active there, every workflow ``enabled: false``, with a
  marker in Mongo. "Recreate default workflows" resets each managed workflow
  to the pack (keeping its on/off state) and creates missing ones.

A *scope* is where an integration is configured: ``"global"`` or a team id
(a team with its own gbrain brain; Sentry is organisation-wide, global only). Global default workflows are public, a
team's are shared with that team — both still visible to integration admins
only.
"""
from __future__ import annotations

import logging
import re
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Awaitable, Callable

import yaml

from app.application.step_normalization import normalize_edges
from app.application.visibility import can_manage_integration, unwrap
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.auth.authorization import get_current_subject

logger = logging.getLogger(__name__)

_NAME = re.compile(r"^[a-z][a-z0-9_-]{0,31}$")
_KEY = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
# Fields of a pack workflow that make up "the definition" (what recreate
# resets and what "modified" compares). Not enabled: turning a default
# workflow on or off does not modify it.
_DEFINITION_FIELDS = ("name", "description", "steps", "brain_access", "brain_write_prefixes", "use_meta_llm", "use_storage")


class IntegrationWorkflowError(Exception):
    """Refused, with the HTTP status the routes answer with."""

    def __init__(self, detail: str, status_code: int = 422) -> None:
        super().__init__(detail)
        self.detail = detail
        self.status_code = status_code


# ── integrations ─────────────────────────────────────────────────────────────


ScopeFn = Callable[[Any, str | None], Awaitable[str | None]]


@dataclass(frozen=True)
class IntegrationSpec:
    name: str
    label: str
    step_types: tuple[dict[str, Any], ...]
    # The scope whose configuration a workflow of *team_id* uses, or None
    # when the integration is not active for it (the team's own, else global).
    active_scope: ScopeFn
    # The scope *team_id* names explicitly (None: global), or None when the
    # integration is not configured there.
    configured_scope: ScopeFn
    # Every configured scope (for seeding at startup).
    all_scopes: Callable[[Any], Awaitable[list[str]]]

    @property
    def type_names(self) -> frozenset[str]:
        return frozenset(t["type"] for t in self.step_types)


def _gbrain_integration(container: Any) -> Any:
    from app.infrastructure.brain.integration import GbrainIntegration

    brain = getattr(container, "brain", None)
    return brain if isinstance(brain, GbrainIntegration) else None


async def _gbrain_active_scope(container: Any, team_id: str | None) -> str | None:
    integ = _gbrain_integration(container)
    if integ is None:
        return None
    brain = await integ.resolve(team_id)
    return brain.brain_id if await brain.safe_config() is not None else None


async def _gbrain_configured_scope(container: Any, team_id: str | None) -> str | None:
    integ = _gbrain_integration(container)
    if integ is None:
        return None
    brain = await integ.team(team_id) if team_id else integ
    return brain.brain_id if await brain.safe_config() is not None else None


async def _gbrain_all_scopes(container: Any) -> list[str]:
    integ = _gbrain_integration(container)
    if integ is None:
        return []
    scopes: list[str] = []
    if await integ.safe_config() is not None:
        scopes.append("global")
    directory = getattr(container, "team_directory", None)
    if directory is not None:
        try:
            teams = await directory.list_teams()
        except Exception:  # noqa: BLE001 - seeding is best effort
            logger.warning("integration packs: listing teams failed", exc_info=True)
            teams = []
        for team in teams:
            child = integ.for_team(team.id, team.name)
            if await child.is_set() and await child.safe_config() is not None:
                scopes.append(team.id)
    return scopes


_GBRAIN_FIELDS_BRAIN = {"name": "brain", "kind": "string", "required": False,
                        "description": "'team' (default: the workflow's team brain, else the global one), 'global', or the workflow's team id"}
_OUTPUT_KEY = {"name": "output_key", "kind": "string", "required": False, "description": "State key of the result (default: the step id)"}

GBRAIN_STEP_TYPES: tuple[dict[str, Any], ...] = (
    {
        "type": "gbrain_events", "label": "gbrain event", "trigger": True,
        "description": "Starts one run per gbrain outbox event (source changed, ingest received, facts pending, embed backlog, GitHub webhook).",
        "fields": [
            _GBRAIN_FIELDS_BRAIN,
            {"name": "types", "kind": "string[]", "required": False,
             "options": ["source_changed", "ingest_received", "github_webhook", "facts_pending", "embed_backlog"]},
            {"name": "poll_interval_s", "kind": "number", "required": False, "default": 60},
            {"name": "start_from", "kind": "string", "required": False, "default": "latest", "options": ["latest", "earliest"]},
            {"name": "output_key", "kind": "string", "required": False, "default": "gbrain_event"},
        ],
    },
    {
        "type": "gbrain_maintenance", "label": "gbrain maintenance", "trigger": False,
        "description": "Runs one inline maintenance phase in bounded batches until gbrain reports it done.",
        "fields": [
            _GBRAIN_FIELDS_BRAIN,
            {"name": "phase", "kind": "string", "required": True},
            {"name": "source_id", "kind": "string", "required": False},
            {"name": "max_items", "kind": "number", "required": False},
            {"name": "max_usd_per_batch", "kind": "number", "required": False},
            {"name": "max_usd", "kind": "number", "required": False},
            {"name": "max_batches", "kind": "number", "required": False, "default": 50},
            {"name": "until_done", "kind": "boolean", "required": False, "default": True},
            {"name": "dry_run", "kind": "boolean", "required": False, "default": False},
            _OUTPUT_KEY,
        ],
    },
    {
        "type": "gbrain_call", "label": "gbrain call", "trigger": False,
        "description": "Calls one allowed gbrain operation (plan_maintenance, submit_maintenance_result, list_events, read operations).",
        "fields": [
            _GBRAIN_FIELDS_BRAIN,
            {"name": "operation", "kind": "string", "required": True},
            {"name": "arguments", "kind": "object", "required": False},
            _OUTPUT_KEY,
        ],
    },
    {
        "type": "gbrain_next_item", "label": "gbrain next item", "trigger": False,
        "description": "Walks a maintenance plan's items one per visit (loop head of an agentic maintenance workflow).",
        "fields": [
            {"name": "items", "kind": "string", "required": True, "description": "A placeholder naming the item list, e.g. {plan.result.items}"},
            {"name": "max_usd", "kind": "number", "required": False, "description": "Budget: stop before an item whose max_usd would exceed it"},
            _OUTPUT_KEY,
        ],
    },
)

async def _sentry_configured(container: Any) -> bool:
    sentry = getattr(container, "sentry", None)
    if sentry is None:
        return False
    try:
        return await sentry.config() is not None
    except Exception:  # noqa: BLE001 - configured but unusable (a secret that cannot be read)
        logger.warning("integration packs: Sentry configuration unreadable", exc_info=True)
        return False


async def _sentry_scope(container: Any, team_id: str | None) -> str | None:
    """Sentry is configured for the whole carrier: every team uses the global
    configuration, and there is no team scope of its own."""
    return "global" if await _sentry_configured(container) else None


async def _sentry_configured_scope(container: Any, team_id: str | None) -> str | None:
    return None if team_id else await _sentry_scope(container, None)


async def _sentry_all_scopes(container: Any) -> list[str]:
    return ["global"] if await _sentry_configured(container) else []


INTEGRATIONS: dict[str, IntegrationSpec] = {
    "gbrain": IntegrationSpec(
        name="gbrain", label="gbrain", step_types=GBRAIN_STEP_TYPES,
        active_scope=_gbrain_active_scope, configured_scope=_gbrain_configured_scope,
        all_scopes=_gbrain_all_scopes,
    ),
    # Its steps are built in (usable without being an integration admin); the
    # spec exists for its default workflow pack.
    "sentry": IntegrationSpec(
        name="sentry", label="Sentry", step_types=(),
        active_scope=_sentry_scope, configured_scope=_sentry_configured_scope,
        all_scopes=_sentry_all_scopes,
    ),
}


def spec_of(integration: str) -> IntegrationSpec:
    spec = INTEGRATIONS.get(integration)
    if spec is None:
        raise IntegrationWorkflowError(f"Unknown integration '{integration}'", 404)
    return spec


def integration_of_steps(steps: Any) -> str | None:
    """The integration whose step types *steps* use (first match), or None."""
    types = {s.get("type") for s in (steps or []) if isinstance(s, dict)}
    for spec in INTEGRATIONS.values():
        if types & spec.type_names:
            return spec.name
    return None


# ── step-type catalogue ──────────────────────────────────────────────────────

_BUILTIN_STEP_TYPES: tuple[tuple[str, str, bool], ...] = (
    ("cron", "Cron", True),
    ("http", "Webhook", True),
    ("pubsub", "Pub/Sub", True),
    ("sentry_trigger", "Sentry trigger", True),
    ("github_trigger", "GitHub trigger", True),
    ("llm", "LLM", False),
    ("mcp", "MCP tool", False),
    ("langgraph-agent", "Agent (LangGraph)", False),
    ("claude-agent", "Agent (Claude)", False),
    ("dynamic", "Dynamic", False),
    ("ask_context", "Ask for context", False),
    ("human_approval", "Approval", False),
    ("execute", "Execute", False),
    ("workflow", "Sub-workflow", False),
    ("sentry", "Sentry", False),
    ("github", "GitHub", False),
    ("http_call", "HTTP call", False),
    ("pubsub_publish", "Pub/Sub publish", False),
    ("data_source", "Data source", False),
    ("combined_datasource", "Combined data source", False),
    ("data", "Data", False),
    ("python", "Python", False),
    ("parallel", "Parallel", False),
    ("join", "Join", False),
    ("proceed_or", "Proceed on first", False),
    ("storage", "Storage", False),
    ("slack", "Slack", False),
    ("switch", "Switch", False),
)
_BUILTIN_INTEGRATION = {"sentry_trigger": "sentry", "sentry": "sentry", "github_trigger": "github", "github": "github"}


async def step_catalogue(container: Any) -> list[dict[str, Any]]:
    """The step types the caller may use: the built-in ones, plus each
    integration's while it is active for the caller's team and the caller may
    modify that integration (its workflows are admin-only)."""
    out: list[dict[str, Any]] = [
        {"type": t, "label": label, "trigger": trigger, "integration": _BUILTIN_INTEGRATION.get(t)}
        for t, label, trigger in _BUILTIN_STEP_TYPES
    ]
    subject = get_current_subject()
    team_id = subject.team_id if subject is not None else None
    for spec in INTEGRATIONS.values():
        if not can_manage_integration(spec.name):
            continue
        try:
            scope = await spec.active_scope(container, team_id)
        except Exception:  # noqa: BLE001 - an unusable integration offers nothing
            logger.warning("step catalogue: %s scope lookup failed", spec.name, exc_info=True)
            scope = None
        if scope is None:
            continue
        out.extend({**t, "integration": spec.name, "scope": scope} for t in spec.step_types)
    return out


async def guard_integration_steps(
    container: Any, steps: Any, team_id: str | None, *, require_active: bool = True,
) -> str | None:
    """Check the integration steps of a workflow being saved.

    Returns the integration to stamp on the workflow (None without such
    steps). Refuses (403) a caller who may not modify the integration, and
    (422) when the integration is not active for the workflow's team or a
    step is misconfigured. *require_active* false (the steps did not change,
    e.g. a workflow only switched off): an inactive integration is no reason
    to refuse.
    """
    from app.core.config import get_settings
    from app.steps.gbrain_steps import validate_gbrain_step

    integration = integration_of_steps(steps)
    if integration is None:
        return None
    spec = spec_of(integration)
    if not can_manage_integration(integration):
        raise IntegrationWorkflowError(
            f"{spec.label} steps can only be saved by someone who may modify the {spec.label} integration "
            "(super admin): workflows using them are integration workflows",
            403,
        )
    if require_active and await spec.active_scope(container, team_id) is None:
        raise IntegrationWorkflowError(
            f"the {spec.label} integration is not active for "
            f"{'team ' + team_id if team_id else 'this carrier'}: configure it (Integrations → {spec.label}) "
            f"before saving a workflow with {spec.label} steps ({', '.join(sorted(spec.type_names))})"
        )
    settings = get_settings()
    errors = [
        e for e in (validate_gbrain_step(s, settings) for s in steps if isinstance(s, dict) and s.get("type") in spec.type_names)
        if e
    ]
    if errors:
        raise IntegrationWorkflowError("; ".join(errors))
    return integration


def workflow_team(visibility: str | None, team_id: str | None) -> str | None:
    """The team whose integration configuration a workflow being saved uses:
    its team when shared with one (the caller's by default), else none (the
    global configuration) — exactly what the runner uses at run time."""
    if visibility != "team":
        return None
    if team_id:
        return team_id
    subject = get_current_subject()
    return subject.team_id if subject is not None else None


# ── packs ────────────────────────────────────────────────────────────────────


@dataclass(frozen=True)
class PackWorkflow:
    default_key: str
    pack_version: str
    definition: dict[str, Any]


@dataclass(frozen=True)
class Pack:
    integration: str
    workflows: tuple[PackWorkflow, ...]
    agents: tuple[dict[str, Any], ...] = field(default_factory=tuple)

    @property
    def version(self) -> str:
        versions = sorted({w.pack_version for w in self.workflows})
        return versions[-1] if versions else "0"


def pack_dir(settings: Any, integration: str) -> Path:
    return Path(getattr(settings, "integration_packs_path", "graphs/integrations")) / integration


def load_pack(base: Path, integration: str) -> Pack | None:
    """The pack of *integration* under *base* (``<base>/*.yaml``), or None.

    A malformed file is skipped with an error in the log; the rest load.
    """
    if not _NAME.match(integration) or not base.is_dir():
        return None
    workflows: list[PackWorkflow] = []
    seen: set[str] = set()
    for path in sorted(base.glob("*.yaml")):
        try:
            raw = yaml.safe_load(path.read_text(encoding="utf-8"))
            if not isinstance(raw, dict):
                raise ValueError("not a mapping")
            key = str(raw.get("default_key") or "")
            if not _KEY.match(key):
                raise ValueError(f"default_key {key!r} must be lower-case letters, digits, '-' or '_'")
            if key in seen:
                raise ValueError(f"default_key {key!r} is used twice")
            version = str(raw.get("pack_version") or "").strip()
            if not version:
                raise ValueError("pack_version is required")
            steps = raw.get("steps")
            if not isinstance(steps, list) or not steps:
                raise ValueError("steps must be a non-empty list")
        except Exception as exc:  # noqa: BLE001 - one bad file must not hide the pack
            logger.error("integration pack %s: %s skipped: %s", integration, path.name, exc)
            continue
        seen.add(key)
        definition = {
            "name": str(raw.get("name") or key),
            "description": str(raw.get("description") or ""),
            "steps": steps,
            "ui": raw.get("ui") or {},
            "brain_access": raw.get("brain_access") or "none",
            "brain_write_prefixes": list(raw.get("brain_write_prefixes") or []),
            "use_meta_llm": bool(raw.get("use_meta_llm", False)),
            "use_storage": bool(raw.get("use_storage", False)),
        }
        workflows.append(PackWorkflow(default_key=key, pack_version=version, definition=definition))
    agents: list[dict[str, Any]] = []
    for path in sorted((base / "agents").glob("*.yaml")) if (base / "agents").is_dir() else []:
        try:
            raw = yaml.safe_load(path.read_text(encoding="utf-8"))
            AgentDefinition.model_validate(raw)
            agents.append(raw)
        except Exception as exc:  # noqa: BLE001
            logger.error("integration pack %s: agent %s skipped: %s", integration, path.name, exc)
    if not workflows:
        return None
    return Pack(integration=integration, workflows=tuple(workflows), agents=tuple(agents))


def managed_by(integration: str) -> str:
    return f"integration:{integration}"


def workflow_id_for(integration: str, default_key: str, scope: str) -> str:
    base = f"{integration}-{default_key}"
    return base if scope == "global" else f"{base}--{scope}"


def _build(pack: Pack, pw: PackWorkflow, scope: str, *, enabled: bool, existing: WorkflowDefinition | None) -> WorkflowDefinition:
    d = pw.definition
    kwargs: dict[str, Any] = dict(
        id=workflow_id_for(pack.integration, pw.default_key, scope),
        name=d["name"], description=d["description"], steps=normalize_edges(d["steps"]), ui=d["ui"],
        brain_access=d["brain_access"], brain_write_prefixes=d["brain_write_prefixes"],
        use_meta_llm=d["use_meta_llm"], use_storage=d["use_storage"], enabled=enabled,
        integration=pack.integration, managed_by=managed_by(pack.integration),
        default_key=pw.default_key, pack_version=pw.pack_version,
        visibility="public" if scope == "global" else "team",
        team_id=None if scope == "global" else scope,
    )
    if existing is not None:
        kwargs.update(created_at=existing.created_at, grants=list(existing.grants))
    return WorkflowDefinition(**kwargs)


def _canonical(defn: dict[str, Any]) -> dict[str, Any]:
    out = {k: defn.get(k) for k in _DEFINITION_FIELDS}
    out["steps"] = normalize_edges(out.get("steps") or [])
    out["brain_write_prefixes"] = list(out.get("brain_write_prefixes") or [])
    return out


def state_of(pack: Pack, pw: PackWorkflow, existing: WorkflowDefinition | None) -> str:
    """``missing`` | ``modified`` | ``default``: how a default workflow compares to its pack."""
    if existing is None or existing.managed_by != managed_by(pack.integration) or existing.default_key != pw.default_key:
        return "missing"
    if existing.pack_version != pw.pack_version:
        return "modified"
    stored = _canonical(existing.model_dump(include=set(_DEFINITION_FIELDS)))
    return "default" if stored == _canonical(pw.definition) else "modified"


class IntegrationPacks:
    """Seeding, listing and recreating the default workflows of integrations."""

    def __init__(self, container: Any) -> None:
        self._c = container

    def _pack(self, integration: str) -> Pack:
        spec_of(integration)
        pack = load_pack(pack_dir(self._c.settings, integration), integration)
        if pack is None:
            raise IntegrationWorkflowError(f"the {integration} integration has no default workflows on this carrier", 404)
        return pack

    def _backend(self) -> Any:
        backend = getattr(self._c, "workflow_backend", None)
        if backend is None:
            raise IntegrationWorkflowError("No workflow backend configured", 503)
        # A system action: written as the integration, not as the caller (the
        # route checked the caller may modify the integration).
        return unwrap(backend)

    async def scope(self, integration: str, team_id: str | None) -> str:
        spec = spec_of(integration)
        scope = await spec.configured_scope(self._c, team_id)
        if scope is None:
            if not team_id:
                where = "this carrier"
            elif integration == "gbrain":
                where = f"team {team_id} (a team without a brain of its own uses the global one)"
            else:
                where = f"team {team_id} ({spec.label} is configured for the whole carrier: omit team_id)"
            raise IntegrationWorkflowError(f"the {spec.label} integration is not configured for {where}", 409)
        return scope

    async def default_workflows(self, integration: str, team_id: str | None) -> list[dict[str, Any]]:
        pack = self._pack(integration)
        scope = await self.scope(integration, team_id)
        backend = self._backend()
        rows: list[dict[str, Any]] = []
        for pw in pack.workflows:
            existing = await backend.get(workflow_id_for(integration, pw.default_key, scope))
            state = state_of(pack, pw, existing)
            rows.append({
                "default_key": pw.default_key,
                "workflow_id": existing.id if state != "missing" and existing is not None else None,
                "state": state,
                "enabled": bool(existing.enabled) if state != "missing" and existing is not None else False,
                "name": pw.definition["name"],
                "description": pw.definition["description"],
                "pack_version": pw.pack_version,
                "installed_version": existing.pack_version if state != "missing" and existing is not None else None,
                "scope": scope,
            })
        return rows

    async def _ensure_agents(self, pack: Pack) -> None:
        backend = getattr(self._c, "agent_backend", None)
        if backend is None or not pack.agents:
            return
        inner = unwrap(backend)
        for raw in pack.agents:
            agent = AgentDefinition.model_validate(raw)
            if await inner.get(agent.id) is None:
                await inner.create(agent)
                logger.info("integration pack %s: agent '%s' created", pack.integration, agent.id)

    async def _write(self, pack: Pack, scope: str, *, reset: bool) -> dict[str, list[str]]:
        backend = self._backend()
        recreated: list[str] = []
        created: list[str] = []
        for pw in pack.workflows:
            wf_id = workflow_id_for(pack.integration, pw.default_key, scope)
            existing = await backend.get(wf_id)
            if existing is not None and existing.managed_by != managed_by(pack.integration):
                # Not ours (a user workflow that took the id): leave it alone.
                logger.warning("integration pack %s: '%s' exists and is not managed by it; skipped", pack.integration, wf_id)
                continue
            if existing is not None and not reset:
                continue
            defn = _build(pack, pw, scope, enabled=bool(existing.enabled) if existing else False, existing=existing)
            if existing is None:
                await backend.create(defn)
                created.append(wf_id)
            else:
                await backend.update(wf_id, defn)
                recreated.append(wf_id)
            await self._c.refresh_runner(wf_id)
        return {"recreated": recreated, "created": created}

    async def seed(self, integration: str, scope: str) -> list[str]:
        """Create the pack's workflows for *scope* once (first activation)."""
        pack = load_pack(pack_dir(self._c.settings, integration), integration)
        markers = getattr(self._c, "integration_pack_markers", None)
        if pack is None or markers is None:
            return []
        if not await markers.claim_seed(integration, scope, pack.version):
            return []
        await self._ensure_agents(pack)
        result = await self._write(pack, scope, reset=False)
        await markers.record(integration, scope, pack_version=pack.version, workflow_ids=result["created"])
        logger.info(
            "integration pack %s seeded for %s: %d workflow(s), all disabled", integration, scope, len(result["created"]),
        )
        return result["created"]

    async def seed_active(self) -> None:
        """Seed every integration's pack where it is active and was never seeded."""
        for spec in INTEGRATIONS.values():
            try:
                scopes = await spec.all_scopes(self._c)
            except Exception:  # noqa: BLE001
                logger.warning("integration packs: %s scopes unavailable", spec.name, exc_info=True)
                continue
            for scope in scopes:
                try:
                    await self.seed(spec.name, scope)
                except Exception:  # noqa: BLE001 - seeding is best effort; recreate repairs it
                    logger.exception("integration pack %s: seeding %s failed", spec.name, scope)

    async def recreate(self, integration: str, team_id: str | None) -> dict[str, list[str]]:
        pack = self._pack(integration)
        scope = await self.scope(integration, team_id)
        await self._ensure_agents(pack)
        result = await self._write(pack, scope, reset=True)
        markers = getattr(self._c, "integration_pack_markers", None)
        if markers is not None:
            await markers.claim_seed(integration, scope, pack.version)
            await markers.record(
                integration, scope, pack_version=pack.version, workflow_ids=result["recreated"] + result["created"],
            )
        return result


async def duplicate_workflow(container: Any, workflow_id: str, name: str | None) -> WorkflowDefinition:
    """A copy of *workflow_id*: new id, ``enabled: false``, not managed by an
    integration pack (so "recreate" never touches it), same integration.

    Read and written through the visibility-scoped backend: the caller must
    see the original, becomes the copy's owner, and keeps its scope.
    """
    backend = getattr(container, "workflow_backend", None)
    if backend is None:
        raise IntegrationWorkflowError("No workflow backend configured", 503)
    source = await backend.get(workflow_id)
    if source is None:
        raise IntegrationWorkflowError(f"Workflow '{workflow_id}' not found", 404)
    if source.integration and not can_manage_integration(source.integration):
        raise IntegrationWorkflowError(f"Workflow '{workflow_id}' not found", 404)
    base = re.sub(r"--[^-].*$", "", source.id)[:80]
    new_id = f"{base}-copy-{uuid.uuid4().hex[:6]}"
    copy_name = (name or "").strip() or f"{source.name or source.id} (copy)"
    copy = WorkflowDefinition(
        id=new_id,
        name=copy_name,
        description=source.description,
        steps=[dict(s) for s in source.steps],
        on_finish=[dict(s) for s in source.on_finish],
        ui=dict(source.ui),
        use_meta_llm=source.use_meta_llm,
        use_storage=source.use_storage,
        brain_access=source.brain_access,
        brain_write_prefixes=list(source.brain_write_prefixes),
        enabled=False,
        integration=source.integration,
        visibility=source.visibility,
        team_id=source.team_id,
    )
    saved = await backend.create(copy)
    await container.refresh_runner(new_id)
    return saved
