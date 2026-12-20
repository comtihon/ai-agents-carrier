"""REST API for AgentDefinition CRUD.

Route ordering note
-------------------
Literal-segment routes (``/types``) are registered BEFORE parameterised routes
(``/{agent_id}``) so that Starlette does not swallow "types" as a path param.
"""
from __future__ import annotations

import logging
from datetime import timedelta
from typing import Any, Literal

import anyio
from fastapi import APIRouter, Depends, HTTPException
from google.cloud import storage
from pydantic import BaseModel, Field

from app.api.dependencies import get_container
from app.domain.models.ownership import Visibility
from app.api.routes.grants import add_grant_routes, present_sharing
from app.application.visibility import (
    ensure_run_visible,
    granted_for_workflow,
    ownership_fields,
    visibility_kwargs,
)
from app.core.config import get_settings
from app.core.container import ApplicationContainer
from app.domain.models.agent_addon import AnyAgentAddon
from app.domain.models.brain_access import BrainAccess
from app.domain.models.agent_definition import AgentDefinition

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/agents", tags=["agents"])


# ─── Request / response models ────────────────────────────────────────────────

class AgentDefinitionRequest(BaseModel):
    id: str
    name: str = ""
    description: str | None = None
    default_runtime: str = "local"
    # Sent to the agent on every run (system_prompt, model, tools, etc.)
    agent_input: dict = Field(default_factory=dict)
    # Docker-specific
    image: str | None = None
    # K8s-specific
    helm_chart: str | None = None
    helm_values: dict = Field(default_factory=dict)
    addons: list[dict] = Field(default_factory=list)
    protocol: Literal["http-poll", "acp"] = "http-poll"
    acp_agent: str | None = None
    # default_runtime "runner": the machine (app.application.runners) it runs on.
    runner_id: str | None = None
    # default_runtime "pool": the runtime pool (app.application.runtime_pools) it runs on.
    pool_id: str | None = None
    # Shared company memory (gbrain) clearance: "none" | "read" | "write".
    brain_access: BrainAccess = "none"
    # Most runs of this agent's runtime at once, across all workflows and
    # users; more runs queue. None = no limit.
    max_concurrency: int | None = Field(default=None, ge=1)
    # None = the default: private when a user creates it, public without auth.
    visibility: Visibility | None = None
    # With visibility "team": which team. Omitted = the caller's own (a
    # super admin may name any team; anyone else only their own).
    team_id: str | None = None


class AgentDefinitionUpdateRequest(BaseModel):
    name: str = ""
    description: str | None = None
    default_runtime: str = "local"
    agent_input: dict = Field(default_factory=dict)
    image: str | None = None
    helm_chart: str | None = None
    helm_values: dict = Field(default_factory=dict)
    # None = omitted by caller -> preserve existing addons on update.
    # Explicit [] = caller intentionally clears addons.
    addons: list[dict] | None = None
    # None = omitted -> keep the stored value (a PUT from an older client must
    # not silently switch an ACP agent back to the poll protocol).
    protocol: Literal["http-poll", "acp"] | None = None
    acp_agent: str | None = None
    runner_id: str | None = None
    pool_id: str | None = None
    # None = omitted -> keep the stored value.
    brain_access: BrainAccess | None = None
    # Omitted -> keep the stored value; explicit null -> no limit.
    max_concurrency: int | None = Field(default=None, ge=1)
    # None = keep the stored visibility.
    visibility: Visibility | None = None
    # With visibility "team": which team. Omitted = the caller's own (a
    # super admin may name any team; anyone else only their own).
    team_id: str | None = None


# ─── Helpers ──────────────────────────────────────────────────────────────────

def _require_backend(container: ApplicationContainer) -> None:
    if container.agent_backend is None:
        raise HTTPException(status_code=501, detail="Agent backend not configured")


def _refuse_builtin(defn: AgentDefinition) -> None:
    """Carrier's own agents stay as carrier defines them (app.application.default_agent)."""
    if defn.builtin:
        raise HTTPException(
            status_code=403,
            detail=f"Agent '{defn.id}' is built into carrier and cannot be changed or deleted; "
                   "create your own agent instead",
        )


async def _repo_guard(coro) -> None:
    """Edits of items from a definition repository (app.application.definition_repos.items)."""
    from app.application.definition_repos.items import RepoError

    try:
        await coro
    except RepoError as exc:
        raise HTTPException(status_code=exc.status_code, detail=str(exc)) from None


_RUNTIMES = ("local", "docker", "k8s", "runner", "pool")


async def _runner_fields(
    container: ApplicationContainer, runtime: str, runner_id: str | None, protocol: str, acp_agent: str | None,
    pool_id: str | None = None,
) -> dict[str, Any]:
    """protocol/acp_agent/runner_id for *runtime*, checking the caller may use the runner.

    A runner executes on someone's machine, so only someone who can see the
    runner (its owner, its team when shared with one, a super admin) may point
    an agent at it. Runner agents always speak ACP.
    """
    if runtime not in _RUNTIMES:
        raise HTTPException(status_code=400, detail=f"Unknown runtime '{runtime}' (one of {', '.join(_RUNTIMES)})")
    if runtime == "pool":
        # Which pool the caller may use (and whether this agent's scope fits
        # the pool's) is checked on save, like any reference. The member
        # decides the machine and its ACP agent.
        backend = getattr(container, "runtime_pool_backend", None)
        pool = await backend.get(pool_id) if backend is not None and pool_id else None
        if pool is None:
            raise HTTPException(status_code=400, detail=f"Runtime pool '{pool_id}' not found" if pool_id else "runtime 'pool' needs pool_id")
        return {"protocol": "acp", "acp_agent": None, "runner_id": None, "pool_id": pool.id}
    if runtime != "runner":
        return {"protocol": protocol, "acp_agent": acp_agent, "runner_id": None, "pool_id": None}
    from app.application.visibility import can_see
    backend = getattr(container, "runner_backend", None)
    runner = await backend.get_runner(runner_id) if backend is not None and runner_id else None
    if runner is None or not can_see(runner):
        raise HTTPException(status_code=400, detail=f"Runner '{runner_id}' not found" if runner_id else "runtime 'runner' needs runner_id")
    if acp_agent and acp_agent not in runner.agents:
        raise HTTPException(status_code=400, detail=f"Runner '{runner.name}' does not offer agent '{acp_agent}'")
    return {"protocol": "acp", "acp_agent": acp_agent or None, "runner_id": runner.id, "pool_id": None}


# ─── Literal-segment routes (must come before /{agent_id}) ───────────────────

@router.get("/types")
async def list_agent_types():
    """Return the supported runtimes."""
    return {
        "runtimes": list(_RUNTIMES),
    }


@router.get("/tools")
async def list_agent_tools():
    """Return the bash-level tools agents can be granted.

    Declared by the operator in ``AGENT_TOOLS``; the UI renders this list in
    the tools addon instead of a hardcoded set. Secret values never leave the
    backend — only the env var names a tool fills, and whether every one of
    them currently resolves.
    """
    settings = get_settings()
    registry = settings.get_agent_tools()
    github_app_ready = False
    if any(e.github_app for spec in registry.values() for e in spec.env.values()):
        from app.infrastructure.integrations.github_app import github_app_tokens

        github_app_ready = await github_app_tokens(settings).tokens_configured()
    tools = []
    for name, spec in registry.items():
        resolved = settings.resolve_tool_env(spec)
        tools.append({
            "name": name,
            "label": spec.label or name,
            "description": spec.description,
            "command": spec.command,
            "env_keys": sorted(spec.env),
            # False when a declared env var has no value behind it — the tool
            # is grantable but will arrive incomplete.
            "configured": all(
                key in resolved or (env_spec.github_app and github_app_ready)
                for key, env_spec in spec.env.items()
            ),
            "cli_tools": sorted(spec.cli_tools),
        })
    return tools


@router.get("/mcp-integrations")
async def list_mcp_integrations():
    """Return all known MCP servers with their enabled state."""
    settings = get_settings()
    return settings.list_mcp_candidates()


def _parse_addons(raw: list[dict]) -> list[AnyAgentAddon]:
    """*raw* as addons; an invalid one (e.g. an unknown MCP permission level) is a 422."""
    from pydantic import TypeAdapter, ValidationError

    try:
        return TypeAdapter(list[AnyAgentAddon]).validate_python(raw)
    except ValidationError as exc:
        problems = "; ".join(
            f"{'.'.join(str(p) for p in err.get('loc', ()))}: {err.get('msg')}" for err in exc.errors()
        )
        raise HTTPException(status_code=422, detail=f"invalid addons: {problems}") from None


# ─── Collection routes ────────────────────────────────────────────────────────

def _present(defn: AgentDefinition, workflow_id: str | None = None) -> dict[str, Any]:
    return present_sharing(defn.model_dump(mode="json"), defn, workflow_id)


async def _workflow_agents(
    container: ApplicationContainer, workflow_id: str | None
) -> list[AgentDefinition]:
    """Agents granted to *workflow_id* the caller cannot otherwise see —
    offered only to someone who can see that workflow."""
    if not workflow_id or container.workflow_backend is None:
        return []
    if await container.workflow_backend.get(workflow_id) is None:
        return []
    return await granted_for_workflow(container.agent_backend, workflow_id).granted()


@router.get("")
async def list_agents(
    view: Literal["full", "summary"] = "full",
    workflow_id: str | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    """List all registered agent definitions.

    ``view=summary`` leaves out ``agent_input`` (which carries the system
    prompt), ``helm_values`` and ``addons`` -- everything a list of agents does
    not draw.  Default stays ``full``.

    ``workflow_id`` (the workflow being edited) adds the agents granted to
    that workflow, each marked ``granted_to_workflow``.
    """
    _require_backend(container)
    assert container.agent_backend is not None
    agents = await container.agent_backend.list()
    granted = await _workflow_agents(container, workflow_id)
    granted_ids = {a.id for a in granted}
    agents += granted
    # Carrier's own agents come last: users' agents are the ones they look for.
    agents.sort(key=lambda a: a.builtin)
    if view == "summary":
        return [
            {
                "id": a.id,
                "name": a.name,
                "description": a.description,
                "default_runtime": a.default_runtime,
                "runner_id": a.runner_id,
                "pool_id": a.pool_id,
                "acp_agent": a.acp_agent,
                # A role agent has its own prompt; one without it (a machine's
                # agent added from the Runners panel) is a runtime, not a role.
                "has_prompt": bool((a.agent_input or {}).get("system_prompt")),
                "max_concurrency": a.max_concurrency,
                "builtin": a.builtin,
                "source": a.source.model_dump(mode="json") if a.source else None,
                **ownership_fields(a),
                **(
                    {"granted_to_workflow": "read"}
                    if a.id in granted_ids else {}
                ),
            }
            for a in agents
        ]
    return [_present(a, workflow_id) for a in agents]


def _require_admin_for_helm(
    helm_chart: str | None, helm_values: dict | None, existing: AgentDefinition | None = None
) -> None:
    """Setting or changing a helm chart / helm values needs ADMIN.

    A chart and its values decide what runs in the cluster under the backend's
    deployment rights; they are an operator decision, not an agent author's.
    Re-sending the stored values unchanged (a UI round trip) or clearing them
    is always allowed.
    """
    from app.infrastructure.auth.authorization import Permission, missing_permission

    if not helm_chart and not helm_values:
        return
    if existing is not None and (helm_chart or None) == (existing.helm_chart or None) \
            and (helm_values or {}) == (existing.helm_values or {}):
        return
    if missing_permission(Permission.ADMIN) is not None:
        raise HTTPException(
            status_code=403,
            detail="Setting an agent's helm_chart or helm_values requires admin permission.",
        )


@router.post("", status_code=201)
async def create_agent(
    body: AgentDefinitionRequest,
    container: ApplicationContainer = Depends(get_container),
):
    """Register a new agent definition."""
    _require_backend(container)
    assert container.agent_backend is not None

    existing = await container.agent_backend.get(body.id)
    if existing is not None:
        raise HTTPException(status_code=409, detail=f"Agent '{body.id}' already exists")
    _require_admin_for_helm(body.helm_chart, body.helm_values)

    runner_fields = await _runner_fields(
        container, body.default_runtime, body.runner_id, body.protocol, body.acp_agent or None, body.pool_id
    )
    defn = AgentDefinition(
        id=body.id,
        name=body.name,
        description=body.description,
        default_runtime=body.default_runtime,  # type: ignore[arg-type]
        agent_input=body.agent_input,
        image=body.image,
        helm_chart=body.helm_chart,
        helm_values=body.helm_values,
        addons=_parse_addons(body.addons),
        brain_access=body.brain_access,
        max_concurrency=body.max_concurrency,
        **runner_fields,
        **visibility_kwargs(body.visibility, body.team_id),
    )
    saved = await container.agent_backend.create(defn)
    return _present(saved)


# ─── Item routes (parameterised — must come AFTER literal-segment routes) ─────

@router.get("/{agent_id}")
async def get_agent(
    agent_id: str,
    workflow_id: str | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    """Get a specific agent definition by ID.

    ``workflow_id``: also find an agent granted to that workflow (if the
    caller can see the workflow).
    """
    _require_backend(container)
    assert container.agent_backend is not None

    defn = await container.agent_backend.get(agent_id)
    if defn is None:
        defn = next(
            (a for a in await _workflow_agents(container, workflow_id) if a.id == agent_id),
            None,
        )
    if defn is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' not found")
    return _present(defn, workflow_id)


@router.put("/{agent_id}")
async def update_agent(
    agent_id: str,
    body: AgentDefinitionUpdateRequest,
    container: ApplicationContainer = Depends(get_container),
):
    """Update an existing agent definition."""
    _require_backend(container)
    assert container.agent_backend is not None

    existing = await container.agent_backend.get(agent_id)
    if existing is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' not found")
    _refuse_builtin(existing)
    _require_admin_for_helm(body.helm_chart, body.helm_values, existing)

    # body.addons is None when the caller omits the field entirely (e.g. a UI
    # form that only round-trips system_prompt/model) — preserve existing
    # addons in that case instead of silently wiping them. An explicit []
    # still clears addons, since that's a deliberate value, not an omission.
    addons = (
        existing.addons
        if body.addons is None
        else _parse_addons(body.addons)
    )
    protocol = existing.protocol if body.protocol is None else body.protocol
    acp_agent = existing.acp_agent if body.protocol is None else (body.acp_agent or None)
    runner_id = body.runner_id
    if body.default_runtime == "runner" and runner_id is None:
        runner_id = existing.runner_id
    if body.default_runtime == "runner" and runner_id == existing.runner_id and body.protocol is None:
        # Unchanged runner: an older client round-trip keeps it as is.
        runner_fields = {"protocol": "acp", "acp_agent": acp_agent, "runner_id": runner_id, "pool_id": None}
    elif body.default_runtime == "pool" and (body.pool_id or existing.pool_id) == existing.pool_id \
            and existing.default_runtime == "pool":
        runner_fields = {"protocol": "acp", "acp_agent": None, "runner_id": None, "pool_id": existing.pool_id}
    else:
        runner_fields = await _runner_fields(
            container, body.default_runtime, runner_id, protocol, acp_agent, body.pool_id or existing.pool_id
        )
    defn = AgentDefinition(
        id=agent_id,
        name=body.name,
        description=body.description,
        default_runtime=body.default_runtime,  # type: ignore[arg-type]
        agent_input=body.agent_input,
        image=body.image,
        helm_chart=body.helm_chart,
        helm_values=body.helm_values,
        created_at=existing.created_at,
        addons=addons,
        brain_access=existing.brain_access if body.brain_access is None else body.brain_access,
        max_concurrency=(
            body.max_concurrency if "max_concurrency" in body.model_fields_set else existing.max_concurrency
        ),
        **runner_fields,
        **visibility_kwargs(body.visibility, body.team_id),
    )
    from app.application.definition_repos import items as repo_items
    await _repo_guard(repo_items.before_save(container, "agent", existing, defn, body.visibility))
    saved = await container.agent_backend.update(agent_id, defn)
    return _present(saved)


@router.delete("/{agent_id}", status_code=204)
async def delete_agent(
    agent_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Delete an agent definition."""
    _require_backend(container)
    assert container.agent_backend is not None

    existing = await container.agent_backend.get(agent_id)
    if existing is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' not found")
    _refuse_builtin(existing)
    from app.application.definition_repos import items as repo_items
    await _repo_guard(repo_items.before_delete(container, "agent", existing))

    await container.agent_backend.delete(agent_id)
    from app.application.runtime_pools import drop_agent_everywhere
    from app.application.visibility import unwrap
    await drop_agent_everywhere(unwrap(getattr(container, "runtime_pool_backend", None)), agent_id)


@router.get("/{agent_id}/addons")
async def get_agent_addons(
    agent_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Return the addons list for an agent."""
    _require_backend(container)
    assert container.agent_backend is not None

    defn = await container.agent_backend.get(agent_id)
    if defn is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' not found")
    return {"addons": [addon.model_dump(mode="json") for addon in defn.addons]}


class AddonsUpdateRequest(BaseModel):
    addons: list[dict] = Field(default_factory=list)


@router.put("/{agent_id}/addons")
async def update_agent_addons(
    agent_id: str,
    body: AddonsUpdateRequest,
    container: ApplicationContainer = Depends(get_container),
):
    """Replace the addons list for an agent."""
    _require_backend(container)
    assert container.agent_backend is not None

    existing = await container.agent_backend.get(agent_id)
    if existing is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' not found")
    _refuse_builtin(existing)

    updated = existing.model_copy(deep=True)
    updated.addons = _parse_addons(body.addons)
    from app.application.definition_repos import items as repo_items
    await _repo_guard(repo_items.before_save(container, "agent", existing, updated))
    saved = await container.agent_backend.update(agent_id, updated)
    return _present(saved)


add_grant_routes(router, "agent")


# ─── S3 addon file browser helpers ───────────────────────────────────────────

async def _resolve_s3_addon(
    container: ApplicationContainer,
    agent_id: str,
    run_id: str,
) -> tuple[str, str]:
    """Load agent + run, resolve template placeholders in addon path.

    Returns (bucket, resolved_path).
    """
    _require_backend(container)
    assert container.agent_backend is not None

    defn = await container.agent_backend.get(agent_id)
    if defn is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' not found")

    addon = defn.s3_addon
    if addon is None:
        raise HTTPException(status_code=404, detail=f"Agent '{agent_id}' has no S3 addon")

    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail=f"Run '{run_id}' not found")
    await ensure_run_visible(container.workflow_backend, run)

    path = addon.path.replace("{workflow_id}", run.id or "")
    path = path.replace("{project_id}", (run.state or {}).get("project_id", ""))
    return (addon.bucket, path)


@router.get("/{agent_id}/s3/files")
async def list_s3_addon_files(
    agent_id: str,
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """List files in the GCS bucket/path resolved from the agent's S3 addon."""
    bucket_name, path = await _resolve_s3_addon(container, agent_id, run_id)

    if not path or not path.strip():
        return {"bucket": bucket_name, "path": path, "files": []}

    def _list() -> list[dict]:
        client = storage.Client()
        bucket = client.bucket(bucket_name)
        blobs = list(bucket.list_blobs(prefix=path))
        return [
            {
                "name": blob.name.split("/")[-1],
                "path": blob.name,
                "size": blob.size,
                "updated": blob.updated.isoformat() if blob.updated else None,
            }
            for blob in blobs
        ]

    files = await anyio.to_thread.run_sync(_list)
    return {"bucket": bucket_name, "path": path, "files": files}


@router.get("/{agent_id}/s3/download")
async def get_s3_signed_url(
    agent_id: str,
    run_id: str,
    file_path: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Generate a short-lived signed URL for a GCS file."""
    bucket_name, resolved_path = await _resolve_s3_addon(container, agent_id, run_id)

    if not resolved_path:
        raise HTTPException(status_code=400, detail="resolved path is empty; cannot validate file_path")
    if not file_path.startswith(resolved_path):
        raise HTTPException(status_code=400, detail="file_path is outside the allowed prefix")

    def _sign() -> str:
        client = storage.Client()
        bucket = client.bucket(bucket_name)
        blob = bucket.blob(file_path)
        if not blob.exists():
            raise HTTPException(status_code=404, detail=f"File '{file_path}' not found")
        return blob.generate_signed_url(
            version="v4",
            expiration=timedelta(minutes=15),
            method="GET",
        )

    signed_url = await anyio.to_thread.run_sync(_sign)
    return {"url": signed_url, "expires_in": 900}
