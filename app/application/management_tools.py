"""Shared implementations of the platform management tools.

The platform's CRUD/query operations over workflows, agent definitions and data
sources are exposed on two surfaces: as chat tools of the internal agent
(``app.infrastructure.orchestration.default_workflow``) and as MCP tools at
``/mcp/management`` (``app.api.mcp.management_server``).  Both call the
functions below, so there is exactly one implementation per operation and the
two surfaces cannot drift apart.

Every function returns the human/LLM-readable string the chat agent has always
returned — the return values are part of the tool contract and are asserted by
tests.  ``ask_user`` deliberately does *not* live here: it pauses the calling
graph via ``interrupt()`` and only makes sense inside the chat agent.
"""
from __future__ import annotations

import asyncio
import functools
import inspect
import json
import logging
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any
from uuid import uuid4

from app.application.definition_repos import items as repo_items
from app.domain.models.graph_run import GraphRun, run_outcome
from app.application.visibility import (
    VisibilityError,
    approval_case_visible,
    approval_exclusions,
    can_see,
    hidden_ids,
    workflow_visible,
)
from app.infrastructure.auth.authorization import Permission, missing_permission
from app.infrastructure.orchestration.yaml_graph import stream_graph_to_pause

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

    from app.infrastructure.config.graph_loader import YamlGraphRegistry
    from app.infrastructure.persistence.agent_backend import AgentDefinitionBackend
    from app.infrastructure.persistence.approval_backend import ApprovalCaseBackend
    from app.infrastructure.persistence.data_artifact_backend import DataArtifactBackend
    from app.infrastructure.persistence.data_source_backend import DataSourceDefinitionBackend
    from app.infrastructure.persistence.event_backend import EventDefinitionBackend
    from app.infrastructure.persistence.mongo import MongoGraphRunRepository
    from app.infrastructure.persistence.script_backend import ScriptDefinitionBackend
    from app.infrastructure.persistence.workflow_backend import WorkflowDefinitionBackend

logger = logging.getLogger(__name__)


# asyncio keeps only a weak reference to a running task, so a fire-and-forget
# continuation can be garbage-collected mid-flight and its exception swallowed.
# Hold a strong reference until it finishes and log any failure.  Both surfaces
# (the chat agent and /mcp/management) share this set — it is process-global on
# purpose, and nothing keys off its identity.
_background_tasks: set[asyncio.Task] = set()


def _refusal(required: Permission) -> str:
    return (
        f"Not permitted: this operation requires the '{required.value}' permission "
        "and the calling identity does not hold a role that grants it."
    )


def requires(permission: Permission):
    """Gate a shared core on *permission*.

    The REST API derives its requirement from the HTTP method, which cannot work
    here: every tool below is reached by one ``POST`` — to ``/mcp/management``, or
    to the chat endpoint that hands the same operations to an LLM. Without a gate
    of their own, holding WRITE (enough to POST) would be enough to delete, and
    holding only READ would still be enough for everything, because the
    management-MCP wrapper checks the ACCESS tier alone.

    The decorator is deliberately on the shared core rather than on either
    surface's wrapper: that is the whole reason this module exists, and a gate
    attached to one surface would simply be bypassed through the other.

    Refusals are returned as text, not raised. These are tool bodies whose return
    value is what the model sees, and every other failure here (unknown id,
    invalid JSON) is reported the same way — including the ownership and
    visibility refusals the scoped backends raise (not the owner, a public
    workflow using a private agent, ...).
    """
    def decorator(fn):
        if inspect.iscoroutinefunction(fn):
            @functools.wraps(fn)
            async def async_gate(*args, **kwargs):
                if missing_permission(permission):
                    logger.warning(
                        "tool %s refused: caller lacks %s", fn.__name__, permission.value
                    )
                    return _refusal(permission)
                try:
                    return await fn(*args, **kwargs)
                except VisibilityError as exc:
                    return f"Refused: {exc.detail}"
            async_gate.required_permission = permission
            return async_gate

        @functools.wraps(fn)
        def gate(*args, **kwargs):
            if missing_permission(permission):
                logger.warning(
                    "tool %s refused: caller lacks %s", fn.__name__, permission.value
                )
                return _refusal(permission)
            return fn(*args, **kwargs)
        gate.required_permission = permission
        return gate

    return decorator


def _spawn_background(coro, label: str) -> None:
    task = asyncio.create_task(coro)
    _background_tasks.add(task)

    def _on_done(finished: asyncio.Task) -> None:
        _background_tasks.discard(finished)
        if finished.cancelled():
            return
        exc = finished.exception()
        if exc is not None:
            logger.error("%s failed: %s", label, exc, exc_info=exc)

    task.add_done_callback(_on_done)


@dataclass(frozen=True)
class ManagementDeps:
    """Everything the management tool cores need, and nothing more."""

    registry: "YamlGraphRegistry"
    run_repository: "MongoGraphRunRepository"
    workflow_backend: "WorkflowDefinitionBackend | None" = None
    agent_backend: "AgentDefinitionBackend | None" = None
    data_source_backend: "DataSourceDefinitionBackend | None" = None
    event_backend: "EventDefinitionBackend | None" = None
    script_backend: "ScriptDefinitionBackend | None" = None
    # Run download manifests written by `data` steps. None means the tools that
    # read them say so rather than pretending a run exported nothing.
    data_artifact_backend: "DataArtifactBackend | None" = None
    # Open/decided approval cases, for the read side of the approval queue.
    # None means the tools that read it say so rather than reporting an empty
    # queue, which would read as "nothing is waiting".
    approval_backend: "ApprovalCaseBackend | None" = None
    # The container's DataSourceExecutor, for the sheet-binding tools that have
    # to make a real Sheets call (probe, preview, retest). It is not optional in
    # practice: an executor built here instead would carry no data stream store,
    # and every data source result is written to a stream and passed on as a
    # reference — so a locally built one raised "no data stream store is
    # configured" on the first call, which made probe_google_sheet unusable and
    # with it the whole binding-authoring path.
    data_source_executor: Any = None
    refresh_runner: "Callable[[str], Awaitable[None]] | None" = None
    refresh_datasources: "Callable[[], Awaitable[None]] | None" = None
    # PubSubSubscriberManager when Pub/Sub triggers are enabled, else None.
    pubsub_subscriber: Any = None
    # The data stream store, so an artifact's BYTES can be returned through the
    # MCP the same way its metadata already is. Without it the only route to
    # the content is the HTTP download, which is guarded by OAuthMiddleware and
    # needs a Zitadel user token -- an MCP client holds an API key and is
    # rejected, so a `data` step's export was reachable from the carrier UI and
    # from nowhere else. Reading it here is not a weaker path to the same
    # thing: this deps object is only built for an already-authenticated
    # management caller, who can already read the run and the artifact's
    # metadata, and a run's data is exactly as sensitive as the run.
    stream_store: Any = None
    # Carrier's user/team directory (app.infrastructure.persistence.team_directory)
    # for the team and user management tools. None: those tools say teams are
    # unavailable, exactly as the REST routes answer 503.
    team_directory: Any = None
    # Connected machines (app.application.runners), for their per-agent
    # concurrency limits. None: those tools say runners are unavailable.
    runner_backend: Any = None
    # Runtime pools (app.application.runtime_pools). None: the pool tools say
    # pools are unavailable.
    runtime_pool_backend: Any = None
    # () -> DefinitionRepoService | None (app.application.definition_repos):
    # the repository tools, and the guard on edits of items from a repository.
    definition_repo_service: "Callable[[], Any] | None" = None


async def _repo_guard(coro: Awaitable[None]) -> str | None:
    """Run a definition-repository check; its refusal as tool text, else None."""
    from app.application.definition_repos.items import RepoError

    try:
        await coro
    except RepoError as exc:
        return f"Refused: {exc}"
    return None


def deps_from_container(
    container: Any,
    refresh_datasources: "Callable[[], Awaitable[None]] | None" = None,
) -> ManagementDeps:
    """Build ``ManagementDeps`` from an ``ApplicationContainer``.

    The data source MCP refresher is not a container attribute (it lives in
    ``app.api.app._make_datasources_refresher``), so it is passed in.
    """
    return ManagementDeps(
        registry=container.yaml_graph_registry,
        run_repository=container.run_repository,
        workflow_backend=getattr(container, "workflow_backend", None),
        agent_backend=getattr(container, "agent_backend", None),
        data_source_backend=getattr(container, "data_source_backend", None),
        event_backend=getattr(container, "event_backend", None),
        script_backend=getattr(container, "script_backend", None),
        data_artifact_backend=getattr(container, "data_artifact_backend", None),
        approval_backend=getattr(container, "approval_backend", None),
        data_source_executor=getattr(container, "data_source_executor", None),
        refresh_runner=getattr(container, "refresh_runner", None),
        refresh_datasources=refresh_datasources,
        pubsub_subscriber=getattr(container, "pubsub_subscriber", None),
        stream_store=getattr(container, "stream_store", None),
        team_directory=getattr(container, "team_directory", None),
        runner_backend=getattr(container, "runner_backend", None),
        runtime_pool_backend=getattr(container, "runtime_pool_backend", None),
        definition_repo_service=getattr(container, "definition_repo_service", None),
    )


# ---------------------------------------------------------------------------
# Resolvers (private helpers over deps)
# ---------------------------------------------------------------------------

async def _unregistered_workflow_ids(deps: ManagementDeps) -> list[str]:
    """Ids that are stored but absent from the registry.

    A workflow whose graph fails to build is logged and skipped by the loader,
    so it never enters the registry — while its definition stays in the backing
    store, untouched. Best-effort: a store that cannot be listed simply yields
    nothing.
    """
    if deps.workflow_backend is None:
        return []
    try:
        stored = await deps.workflow_backend.list()
    except Exception as exc:  # pragma: no cover - defensive
        logger.warning("could not list stored workflows: %s", exc)
        return []
    registered = {d["id"] for d in deps.registry.list_definitions()}
    return sorted(d.id for d in stored if d.id not in registered)


async def _resolve_workflow_id(deps: ManagementDeps, query: str):
    """Returns (resolved_id, None) or (None, error_str).

    Resolution prefers the registry, then falls back to the backing store. The
    fallback is what makes a broken workflow repairable: one whose graph fails
    to build is skipped by the loader, so registry-only resolution rendered it
    simultaneously invisible to `get_workflow` and unreachable by
    `update_workflow` — the two tools needed to diagnose and fix it. The
    definition was never gone, only unresolvable.
    """
    defs = [d for d in deps.registry.list_definitions() if can_see(d)]
    for d in defs:
        if d["id"] == query:
            return d["id"], None
    for d in defs:
        if d.get("name", "").lower() == query.lower():
            return d["id"], None
    matches = [d for d in defs if query.lower() in d["id"].lower() or query.lower() in d.get("name", "").lower()]
    if len(matches) == 1:
        return matches[0]["id"], None
    if matches:
        cands = ", ".join(f"{d['id']} ({d.get('name', d['id'])})" for d in matches)
        return None, f"Ambiguous — multiple matches: {cands}"

    # Registry miss: the store may still hold it (build failure, or a
    # definition saved since the last refresh). Exact id only — fuzzy matching
    # against unbuildable workflows would be guessing.
    if deps.workflow_backend is not None:
        try:
            stored = await deps.workflow_backend.get(query)
        except Exception as exc:  # pragma: no cover - defensive
            logger.warning("workflow store lookup for %r failed: %s", query, exc)
            stored = None
        if stored is not None:
            logger.info(
                "workflow '%s' resolved from the store, not the registry — "
                "its graph most likely failed to build",
                query,
            )
            return stored.id, None

    available = ", ".join(f"{d['id']} ({d.get('name', d['id'])})" for d in defs) or "none"
    message = f"Workflow '{query}' not found. Available: {available}"
    broken = await _unregistered_workflow_ids(deps)
    if broken:
        message += (
            ". Stored but not registered (their graphs failed to build): "
            + ", ".join(broken)
        )
    return None, message


async def _resolve_agent_id(deps: ManagementDeps, query: str):
    """Returns (resolved_id, None) or (None, error_str)."""
    if deps.agent_backend is None:
        return None, "agent_backend not configured"
    agents = await deps.agent_backend.list()
    # exact id match
    for a in agents:
        if a.id == query:
            return a.id, None
    # exact name match (case-insensitive)
    for a in agents:
        if a.name.lower() == query.lower():
            return a.id, None
    # substring match
    matches = [a for a in agents if query.lower() in a.id.lower() or query.lower() in a.name.lower()]
    if len(matches) == 1:
        return matches[0].id, None
    if matches:
        cands = ", ".join(f"{a.id} ({a.name})" for a in matches)
        return None, f"Ambiguous — multiple matches: {cands}"
    return None, f"No agent found matching '{query}'. Available: {', '.join(f'{a.id} ({a.name})' for a in agents)}"


async def _resolve_datasource_id(deps: ManagementDeps, query: str):
    """Returns (resolved_id, None) or (None, error_str)."""
    if deps.data_source_backend is None:
        return None, "data_source_backend not configured"
    sources = await deps.data_source_backend.list()
    for s in sources:
        if s.id == query:
            return s.id, None
    for s in sources:
        if (s.name or "").lower() == query.lower():
            return s.id, None
    matches = [
        s for s in sources
        if query.lower() in s.id.lower() or query.lower() in (s.name or "").lower()
    ]
    if len(matches) == 1:
        return matches[0].id, None
    if matches:
        cands = ", ".join(f"{s.id} ({s.name})" for s in matches)
        return None, f"Ambiguous — multiple matches: {cands}"
    available = ", ".join(f"{s.id} ({s.name})" for s in sources) or "none"
    return None, f"Data source '{query}' not found. Available: {available}"


async def _resolve_event_id(deps: ManagementDeps, query: str):
    """Returns (resolved_id, None) or (None, error_str)."""
    if deps.event_backend is None:
        return None, "event_backend not configured"
    events = await deps.event_backend.list()
    for e in events:
        if e.id == query:
            return e.id, None
    for e in events:
        if (e.name or "").lower() == query.lower():
            return e.id, None
    matches = [
        e for e in events
        if query.lower() in e.id.lower() or query.lower() in (e.name or "").lower()
    ]
    if len(matches) == 1:
        return matches[0].id, None
    if matches:
        cands = ", ".join(f"{e.id} ({e.name})" for e in matches)
        return None, f"Ambiguous — multiple matches: {cands}"
    available = ", ".join(f"{e.id} ({e.name})" for e in events) or "none"
    return None, f"Event '{query}' not found. Available: {available}"


async def _resolve_script_id(deps: ManagementDeps, query: str):
    """Accept a script id or its display name, like the other resolvers."""
    if deps.script_backend is None:
        return None, "Script library not configured."
    found = await deps.script_backend.get(query)
    if found is not None:
        return found.id, None
    found = await deps.script_backend.get_by_name(query)
    if found is not None:
        return found.id, None
    return None, f"Script '{query}' not found."


async def _publish_datasources(deps: ManagementDeps) -> None:
    if deps.refresh_datasources is not None:
        try:
            await deps.refresh_datasources()
        except Exception:
            logger.exception("chat_agent: datasource tool refresh failed")


# ---------------------------------------------------------------------------
# Workflow / run tools
# ---------------------------------------------------------------------------

@requires(Permission.READ)
def list_workflows(deps: ManagementDeps) -> str:
    defs = [d for d in deps.registry.list_definitions() if can_see(d)]
    if not defs:
        return "No workflows are currently configured."
    # DISABLED is called out inline so a workflow that refuses to start is
    # identifiable from the listing, without fetching each definition.
    lines = [
        f"- **{d['id']}** ({d.get('name', d['id'])})"
        + ("" if d.get("enabled", True) else " [DISABLED]")
        + f": {(d.get('description') or '').strip()}"
        for d in defs
    ]
    return "\n".join(lines)


@requires(Permission.WRITE)
async def run_workflow(
    deps: ManagementDeps,
    workflow_id: str,
    request: str,
    stream_fn: Any | None = None,
) -> str:
    """Start a workflow run and stream it to its first pause in the background.

    ``stream_fn`` exists only as a seam: the chat agent passes its own
    module-level ``stream_graph_to_pause`` binding so that tests patching
    ``default_workflow.stream_graph_to_pause`` still intercept the call.
    """
    stream = stream_fn or stream_graph_to_pause

    resolved, err = await _resolve_workflow_id(deps, workflow_id)
    if err:
        return err
    workflow_id = resolved
    runner = deps.registry.get(workflow_id)
    if runner is None:
        return f"Workflow '{workflow_id}' not found."

    from app.application.run_control import WorkflowDisabledError, ensure_workflow_enabled
    try:
        ensure_workflow_enabled(runner)
    except WorkflowDisabledError as exc:
        return exc.detail

    run_id = str(uuid4())
    child_run = GraphRun(
        id=run_id,
        graph_id=workflow_id,
        user_request=request,
        status="running",
        step_statuses={s["id"]: "pending" for s in runner.steps},
    )
    await deps.run_repository.create(child_run)
    _spawn_background(
        stream(runner, child_run, deps.run_repository, {"request": request}),
        f"run {run_id} of workflow {workflow_id}",
    )
    logger.info("chat_agent: spawned '%s' as run %s", workflow_id, run_id)
    return json.dumps({
        "__event__": "workflow_started",
        "run_id": run_id,
        "workflow_id": workflow_id,
        "workflow_name": runner.name,
    })


@requires(Permission.READ)
async def list_runs(
    deps: ManagementDeps, workflow_id: str | None = None, limit: int = 10
) -> str:
    hidden = await hidden_ids(deps.workflow_backend)
    if workflow_id and workflow_id in hidden:
        return "No runs found."
    runs = await deps.run_repository.list_recent(
        limit=min(limit, 20),
        workflow_id=workflow_id,
        **({"exclude_workflow_ids": hidden} if hidden else {}),
    )

    if not runs:
        return "No runs found."
    lines = [
        f"- **{r.id}** ({r.graph_id}) — status: {r.status}"
        + (f", started: {r.created_at}" if getattr(r, "created_at", None) else "")
        for r in runs
    ]
    return "\n".join(lines)


# Caps for get_run's rendering: enough to see what a run produced, bounded so a
# run carrying a large fetch cannot flood the caller's context.
_GET_RUN_MAX_KEYS = 12
_GET_RUN_MAX_CHARS = 600


def _compact(value: Any) -> str:
    """JSON-encode *value* on one line, truncated, with its size noted."""
    try:
        text = json.dumps(value, default=str, ensure_ascii=False)
    except Exception:  # noqa: BLE001 — rendering must never break the tool
        text = str(value)
    if len(text) <= _GET_RUN_MAX_CHARS:
        return text
    return f"{text[:_GET_RUN_MAX_CHARS]}… [{len(text)} chars total]"


@requires(Permission.READ)
async def get_run(deps: ManagementDeps, run_id: str) -> str:
    run = await deps.run_repository.get(run_id)
    if run is None or not await workflow_visible(deps.workflow_backend, getattr(run, "graph_id", None)):
        return f"Run '{run_id}' not found."
    parts = [
        f"Run: {run.id}",
        f"Workflow: {run.graph_id}",
        f"Status: {run.status}",
    ]
    outcome = run_outcome(run)
    if outcome and outcome != run.status:
        parts.append(f"Outcome: {outcome}")
    pause = getattr(run, "pause", None)
    if pause is not None:
        parts.append(f"Paused until {pause.resume_at.isoformat()} ({pause.reason}, step {pause.step_id})")
    if run.step_statuses:
        parts.append("Steps:")
        for step_id, status in run.step_statuses.items():
            parts.append(f"  - {step_id}: {status}")
    if run.state:
        # Render every non-internal state value, compactly. The previous version
        # only surfaced `.error` and `.status` sub-keys, so a step whose output was
        # any other shape showed as a bare key name — which made this tool unable
        # to answer the question it exists for ("what did the run actually
        # produce?"). Values are JSON-encoded and truncated instead, so the shape
        # is always visible and the response still cannot run away.
        output_keys = [k for k in run.state if not k.startswith("_")]
        if output_keys:
            parts.append("State keys: " + ", ".join(output_keys))
            for k in output_keys[:_GET_RUN_MAX_KEYS]:
                parts.append(f"  {k}: {_compact(run.state[k])}")
            if len(output_keys) > _GET_RUN_MAX_KEYS:
                parts.append(
                    f"  … {len(output_keys) - _GET_RUN_MAX_KEYS} more key(s) not shown"
                )
    # A run carries no `error` attribute; failures are recorded in state by the
    # step that caught them (`error`) and by the fail sentinel
    # (`__failed_step__`). Reading run.error raised AttributeError here, which
    # made get_run fail for every run, successful ones included.
    state = run.state if isinstance(run.state, dict) else {}
    failed_step = state.get("__failed_step__")
    if failed_step:
        parts.append(f"Failed step: {failed_step}")
    err = state.get("error")
    if err:
        parts.append(f"Error: {str(err)[:500]}")
    return "\n".join(parts)


# ---------------------------------------------------------------------------
# Run data downloads
# ---------------------------------------------------------------------------
#
# Two origins, one mechanism. A `data` step's curated exports are listed by
# default; the data source results already in the run's state are described in
# exactly the same shape behind an opt-in, and both are fetched from the same
# URL. That is deliberate: the data node is how data leaves the system, so a
# data source result rides the same rails rather than getting a reader of its
# own.
#
# A datasource entry is resolved by looking inside the state of the run named
# in the call, never by opening a stream id the caller supplied -- a tool that
# opened any `ds_*` id on request would be a cross-run read primitive. Doing it
# through the run makes a result exactly as accessible as the run that produced
# it, which is the rule the whole surface already follows.

def _download_path(artifact: Any) -> str:
    """Where an agent fetches the artifact's bytes.

    The REST manifest returns this path relative to the API root, which is what
    the frontend joins against its own base URL.  A tool caller has no such
    base, so the configured API prefix is included here — the point of the tool
    is that the URL it hands back is one that works.
    """
    from app.core.config import get_settings

    prefix = (getattr(get_settings(), "api_prefix", "") or "").rstrip("/")
    return f"{prefix}/runs/{artifact.run_id}/data/{artifact.id}"


def _render_artifact(artifact: Any) -> str:
    """One manifest entry, on one line.

    ``truncated`` is spelled out rather than shown as a flag: the whole risk of
    this feature is somebody treating a prefix as the complete answer, and an
    LLM reading `truncated: true` in a list of fields is exactly the reader
    most likely to skip past it.
    """
    source = f"{artifact.source_id}.{artifact.operation}".strip(".")
    what = (
        f"{artifact.items} item(s)" if artifact.shape == "list" else "1 document"
    )
    warning = (
        " — INCOMPLETE: this is a truncated prefix of the data, not the whole "
        "answer" if artifact.truncated else ""
    )
    return (
        f"- **{artifact.id}** {artifact.name} [{artifact.origin}] "
        f"({artifact.format}, {what}, {artifact.bytes} bytes) from step "
        f"'{artifact.step_id}'"
        + (f" via {source}" if source else "")
        + f" — download: {_download_path(artifact)}"
        + f" — expires: {artifact.expires_at.isoformat()}"
        + warning
    )


def _datasource_ttl() -> float:
    """How long an unpinned data source result is good for.

    The ordinary spill window, because a datasource entry is *not* pinned. A
    manifest that quoted the artifact TTL for it would be promising a week of
    availability for bytes the sweep takes in six hours.
    """
    from app.core.config import get_settings

    return float(getattr(get_settings(), "stream_ttl_seconds", 0.0) or 0.0)


@requires(Permission.READ)
async def list_run_data(
    deps: ManagementDeps, run_id: str, include_datasource: bool = False
) -> str:
    from app.application.data_artifacts import list_run_artifacts

    run = await deps.run_repository.get(run_id)
    if run is None or not await workflow_visible(deps.workflow_backend, getattr(run, "graph_id", None)):
        return f"Run '{run_id}' not found."
    rows = await list_run_artifacts(
        deps.data_artifact_backend,
        run,
        include_datasource=include_datasource,
        datasource_ttl_seconds=_datasource_ttl(),
    )
    if not rows:
        hint = (
            "" if include_datasource else
            " Pass include_datasource=true to list the raw data source results "
            "this run fetched as well."
        )
        if deps.data_artifact_backend is None and not include_datasource:
            return (
                "Curated exports are unavailable: this backend has no data "
                "artifact store configured." + hint
            )
        return (
            f"Run '{run_id}' has no downloadable data. Either it ran no `data` "
            f"step, or every selection that step declared resolved to nothing."
            + hint
        )
    return "\n".join(_render_artifact(a) for a in rows)


@requires(Permission.READ)
async def get_run_data_artifact(
    deps: ManagementDeps, run_id: str, artifact_id: str
) -> str:
    from app.application.data_artifacts import find_run_artifact

    run = await deps.run_repository.get(run_id)
    if run is None or not await workflow_visible(deps.workflow_backend, getattr(run, "graph_id", None)):
        return f"Run '{run_id}' not found."
    artifact = await find_run_artifact(
        deps.data_artifact_backend,
        run,
        artifact_id,
        datasource_ttl_seconds=_datasource_ttl(),
    )
    if artifact is None:
        return f"No data artifact '{artifact_id}' for run '{run_id}'."
    lines = [
        f"Artifact: {artifact.id}",
        f"Run: {artifact.run_id}",
        f"Step: {artifact.step_id}",
        f"Name: {artifact.name}",
        f"Origin: {artifact.origin}",
        f"Format: {artifact.format} (filename {artifact.filename})",
        f"Shape: {artifact.shape}",
        f"Items: {artifact.items}",
        f"Stored bytes: {artifact.bytes}",
        f"Truncated: {artifact.truncated}",
        f"Created: {artifact.created_at.isoformat()}",
        f"Expires: {artifact.expires_at.isoformat()}",
        f"Download: {_download_path(artifact)}",
    ]
    source = f"{artifact.source_id}.{artifact.operation}".strip(".")
    if source:
        lines.append(f"Source: {source}")
    if artifact.origin == "datasource":
        lines.append(
            "Note: this is a raw data source result, not a curated export. It "
            "is not pinned, so it is swept on the ordinary stream TTL at the "
            "expiry above and the download then returns 410."
        )
    if artifact.truncated:
        lines.append(
            "WARNING: this artifact is a truncated prefix of the data, not the "
            "whole answer. Do not present a download of it as complete."
        )
    lines.append(
        "Read the bytes with read_run_data_artifact; the Download URL above "
        "needs a Zitadel user token and will reject an API key."
    )
    return "\n".join(lines)


# How much artifact content one read returns. Sized for a management client's
# context rather than for the artifact: a monthly metrics export is a few KB
# and arrives whole, while a 200 MB CSV is paged rather than refused.
_ARTIFACT_READ_LIMIT = 200_000


@requires(Permission.READ)
async def read_run_data_artifact(
    deps: ManagementDeps,
    run_id: str,
    artifact_id: str,
    offset: int = 0,
    limit: int = _ARTIFACT_READ_LIMIT,
) -> str:
    """Return an artifact's actual content, paged.

    Exists because the HTTP download at ``/api/v1/runs/{id}/data/{artifact}``
    is authenticated by ``OAuthMiddleware`` and needs a Zitadel *user* token.
    That is the right gate for that route -- a run's data is as sensitive as
    the run -- but it means an MCP client, which authenticates with an API key,
    could read an artifact's metadata and never its bytes. A workflow whose
    whole point was to produce a file was therefore usable from the carrier UI
    and from nowhere else.

    This is not a weaker door onto the same room. The caller has already been
    authenticated by the management server and can already read the run itself
    and this artifact's metadata through the tools next to this one; the bytes
    are the same sensitivity as both. The gate is unchanged for the HTTP route.

    Content is decoded as UTF-8 and returned as text, so this suits JSON, JSONL
    and CSV -- the three formats a ``data`` step produces. Paging is by BYTE
    offset, and a page boundary may split a multi-byte character or a line;
    callers concatenate the pages and parse the whole.
    """
    from app.application.data_artifacts import (
        DataArtifactError,
        find_run_artifact,
        prepare_download,
    )
    from app.infrastructure.datasources.datastream import StreamGone

    run = await deps.run_repository.get(run_id)
    if run is None or not await workflow_visible(deps.workflow_backend, getattr(run, "graph_id", None)):
        return f"Run '{run_id}' not found."
    artifact = await find_run_artifact(
        deps.data_artifact_backend,
        run,
        artifact_id,
        datasource_ttl_seconds=_datasource_ttl(),
    )
    if artifact is None:
        return f"No data artifact '{artifact_id}' for run '{run_id}'."

    store = deps.stream_store
    if store is None:
        return (
            "No data stream store is configured on this backend, so artifact "
            "content cannot be read."
        )

    offset = max(0, int(offset))
    limit = max(1, min(int(limit), _ARTIFACT_READ_LIMIT))

    try:
        download = await prepare_download(store, artifact)
    except StreamGone as exc:
        # The same distinction the HTTP route draws with 410: the artifact is
        # a real thing this run produced and the bytes are gone, which is a
        # different fact from "no such artifact".
        return (
            f"The bytes of artifact '{artifact_id}' are gone (swept or "
            f"deleted): {exc}"
        )
    except DataArtifactError as exc:
        return f"Artifact '{artifact_id}' cannot be read: {exc}"

    # Walk the stream, keeping only the window asked for. The chunks are
    # consumed either way -- prepare_download opens a real read -- but nothing
    # outside the window is retained, so reading page 40 of a large export
    # costs time rather than memory.
    collected = bytearray()
    seen = 0
    truncated_here = False
    async for chunk in download.chunks:
        if not chunk:
            continue
        start = max(0, offset - seen)
        if start < len(chunk):
            collected.extend(chunk[start : start + (limit - len(collected))])
        seen += len(chunk)
        if len(collected) >= limit:
            truncated_here = True
            break

    text = bytes(collected).decode("utf-8", errors="replace")
    header = [
        f"Artifact: {artifact.id} ({artifact.format}, {artifact.items} items, "
        f"{artifact.bytes} stored bytes)",
        f"Bytes {offset}-{offset + len(collected)} of this read.",
    ]
    if artifact.truncated:
        header.append(
            "WARNING: the artifact itself is a truncated prefix of the data. "
            "Do not present it as complete."
        )
    if truncated_here:
        header.append(
            f"More content follows. Read on with offset="
            f"{offset + len(collected)}."
        )
    return "\n".join(header) + "\n---\n" + text


# ---------------------------------------------------------------------------
# Approval reads
# ---------------------------------------------------------------------------
#
# `approve_run` and `reject_run` have existed for a while; reading the case they
# decide has not. That was survivable while every case was "delete N rows", and
# it is not any more: a case now carries `change_kind`, a `details` map, and a
# cell-level `affected_sample` -- and for a generated (tier-2) write, `details`
# says whether a language model wrote the code that produced those values. An
# agent holding WRITE could approve exactly that, blind. These two tools are
# what make an informed decision possible, so they sit at READ alongside the
# GET routes in `app.api.routes.approvals` that answer the same questions.

# Cases one call will list. The queue is a human work list; past a couple of
# dozen the answer to "what is waiting" is "too much", not a longer page.
_APPROVAL_LIST_MAX = 50
# Characters of any one rendered value. A `params` map can carry a whole
# request body, and a tool response is somebody's context window.
_APPROVAL_VALUE_CHARS = 400
# Sample entries shown in full. The sample exists so a decider can recognise
# what is about to change, which the first several rows do.
_APPROVAL_SAMPLE_ITEMS = 10


def _approval_line(case: Any) -> str:
    verdict = ""
    if case.meta_llm is not None:
        confidence = (
            f", confidence {case.meta_llm.confidence:.2f}"
            if case.meta_llm.confidence is not None else ""
        )
        verdict = (
            f" — meta-LLM: {case.meta_llm.decision}{confidence}"
            + (" (autonomous)" if case.meta_llm.autonomous else "")
        )
    return (
        f"- **{case.id}** [{case.status}] {case.change_kind} via "
        f"{case.datasource_name or case.datasource_id}.{case.operation} "
        f"[{case.method}] — {case.affected_rows} row(s)"
        + (f", workflow '{case.workflow_name or case.workflow_id}'"
           if (case.workflow_name or case.workflow_id) else "")
        + (f", run {case.run_id}" if case.run_id else "")
        + f", opened {case.created_at.isoformat()}"
        + verdict
    )


@requires(Permission.READ)
async def list_pending_approvals(deps: ManagementDeps, limit: int = 20) -> str:
    if deps.approval_backend is None:
        return (
            "Approvals are unavailable: this backend has no approval store "
            "configured, so destructive operations run ungated."
        )
    # A summary read: the line below quotes the id, the kind, the source, the
    # operation, the row count and the verdict, and none of the bulky fields.
    # get_approval is what carries those, which the tool tells the caller to
    # use before deciding anything.
    cases = await deps.approval_backend.list(
        status="pending", limit=max(1, min(limit, _APPROVAL_LIST_MAX)), summary=True,
        **await approval_exclusions(deps),
    )
    if not cases:
        return "No approvals are waiting."
    return "\n".join(
        [f"{len(cases)} approval(s) waiting:"]
        + [_approval_line(c) for c in cases]
        + ["Call get_approval with an id before approving or rejecting it."]
    )


@requires(Permission.READ)
async def get_approval(deps: ManagementDeps, case_id: str) -> str:
    if deps.approval_backend is None:
        return (
            "Approvals are unavailable: this backend has no approval store "
            "configured, so destructive operations run ungated."
        )
    case = await deps.approval_backend.get(case_id)
    if case is None or not await approval_case_visible(deps, case):
        return f"Approval case '{case_id}' not found."

    parts = [
        f"Case: {case.id}",
        f"Status: {case.status}",
        f"Change kind: {case.change_kind}",
        f"Data source: {case.datasource_name or case.datasource_id}",
        f"Operation: {case.operation} [{case.method}]",
        f"Affected rows: {case.affected_rows}",
        f"Surface: {case.surface}",
        f"Opened: {case.created_at.isoformat()}",
    ]
    if case.workflow_id or case.workflow_name:
        parts.append(f"Workflow: {case.workflow_name or case.workflow_id}")
    if case.run_id:
        parts.append(f"Run: {case.run_id}" + (f" step '{case.step_id}'" if case.step_id else ""))
    if case.endpoint:
        parts.append(f"Endpoint: {case.endpoint}")

    if case.details:
        # The `details` map is where a tier-2 write says that generated code
        # produced these values. Rendered before the sample, because it changes
        # how much the sample is worth trusting.
        parts.append("Details:")
        for key, value in case.details.items():
            parts.append(f"  {key}: {_clip(str(value))}")
    if case.targets:
        parts.append("Targets: " + _clip(", ".join(str(t) for t in case.targets)))
    if case.params:
        parts.append("Params:")
        for key, value in case.params.items():
            parts.append(f"  {key}: {_clip(_compact(value))}")
    if case.affected_sample:
        shown = case.affected_sample[:_APPROVAL_SAMPLE_ITEMS]
        parts.append(f"Affected sample ({len(shown)} of {len(case.affected_sample)}):")
        for entry in shown:
            parts.append(f"  {_clip(entry if isinstance(entry, str) else _compact(entry))}")
    if case.meta_llm is not None:
        verdict = case.meta_llm
        parts.append(
            f"Meta-LLM verdict: {verdict.decision}"
            + (f" (confidence {verdict.confidence:.2f})"
               if verdict.confidence is not None else "")
            + (" — AUTONOMOUS: it decided on its own and the run is holding for "
               "the veto window" if verdict.autonomous else "")
        )
        if verdict.reason:
            parts.append(f"  reason: {_clip(verdict.reason)}")
        if verdict.model:
            parts.append(f"  model: {verdict.model}, history seen: {verdict.history_size}")
    if case.veto_deadline is not None:
        parts.append(f"Veto deadline: {case.veto_deadline.isoformat()}")
    if case.decided_at is not None:
        parts.append(
            f"Decided: {case.decided_at.isoformat()} by "
            f"{case.decided_by_name or case.decision_source or 'unknown'}"
            + (f" — {_clip(case.reason)}" if case.reason else "")
        )
    return "\n".join(parts)


def _clip(text: str) -> str:
    if len(text) <= _APPROVAL_VALUE_CHARS:
        return text
    return f"{text[:_APPROVAL_VALUE_CHARS]}… [{len(text)} chars total]"


async def _combined_errors(
    deps: "ManagementDeps", steps: Any, workflow_id: str | None = None,
) -> list[str]:
    """Save-time problems of combined_datasource steps (parts, refs, sources, scripts)."""
    from app.application.visibility import sources_for_workflow
    from app.infrastructure.orchestration.combined_datasource import combined_step_errors

    return await combined_step_errors(
        steps,
        data_source_backend=sources_for_workflow(deps.data_source_backend, workflow_id),
        script_backend=deps.script_backend,
    )


def _sandbox_denial(steps: Any) -> str | None:
    """Refusal message when the calling principal may not disable the sandbox.

    Returns a string because these functions are MCP tool bodies: their return
    value is what the model sees, so a refusal has to be readable text rather than
    an exception. `None` means allowed.

    The permissions come from the ambient principal set by the authenticating ASGI
    wrapper — FastMCP hands tools no request object. An unauthenticated caller
    resolves to no permissions and is therefore refused, which is the safe default.
    """
    from app.infrastructure.auth.authorization import get_current_permissions
    from app.infrastructure.auth.sandbox_guard import (
        SandboxNotPermittedError,
        assert_sandbox_allowed,
    )

    try:
        assert_sandbox_allowed(steps, get_current_permissions())
    except SandboxNotPermittedError as exc:
        return str(exc)
    return None


def _implicit_edge_note(edges: list[tuple[str, str]]) -> str:
    """Name the edges that came from step order rather than from a `next`.

    A step that declares no destination falls through to the next one in the
    array, so a step list can mean more than it says. Writing those edges out is
    normalisation's job; saying so is this note's, because an author who did not
    intend one has no other way to notice — that silence is what let a workflow
    wire its own tail into a branch and post the same digest eleven times.
    """
    if not edges:
        return ""
    return (
        " Note: step order implied "
        + ", ".join(f"{src} → {dst}" for src, dst in edges)
        + ". These are now explicit `next` values; set `next: END` on a step that"
        " should terminate instead."
    )


def _captured_note(captured: list[str]) -> str:
    """Tell the model which python bodies became library scripts.

    Silent rewriting would make the agent re-send inline code it thinks is still
    inline; naming the ids lets it reference them directly next time.
    """
    if not captured:
        return ""
    return (
        " Inline python bodies were saved to the script library as "
        + ", ".join(f"'{sid}'" for sid in captured)
        + " and the steps now reference them by script_id."
    )


@requires(Permission.READ)
async def get_workflow(
    deps: ManagementDeps, workflow_id: str, include_steps: bool = True
) -> str:
    """Read one workflow in full: its flags and its steps.

    list_workflows returns only id, name and description, so until this existed
    the steps and the flags were unreadable from here -- while update_workflow
    replaces the *entire* step list. That combination is the dangerous one: an
    update had to be composed blind, and a caller who did not already know the
    current steps could only overwrite them. Read this first.

    It also surfaces `use_storage`, which is otherwise invisible: a `storage`
    step in a workflow whose flag is off fails at run time, and there was no way
    to check the flag beforehand.

    Args:
        workflow_id: The workflow id or its display name.
        include_steps: False for flags only, when the step list is long.
    """
    if deps.workflow_backend is None:
        return "Workflow backend not configured."
    resolved, err = await _resolve_workflow_id(deps, workflow_id)
    if err:
        return err
    defn = await deps.workflow_backend.get(resolved)
    if defn is None:
        return f"Workflow '{workflow_id}' not found."

    steps = defn.steps or []
    lines = [
        f"Workflow: {defn.id}",
        f"Name: {defn.name or '(unnamed)'}",
        f"Description: {defn.description or '(none)'}",
        f"Enabled: {defn.enabled}",
        f"Use storage: {defn.use_storage}",
        f"Use meta LLM: {defn.use_meta_llm}",
        f"Fail on quota: {defn.fail_on_quota}",
        f"Brain access: {defn.brain_access}",
        f"Brain write prefixes: {', '.join(defn.brain_write_prefixes) or '(none)'}",
        f"Read-only: {defn.readonly}",
        f"Steps: {len(steps)}"
        + (" — " + ", ".join(f"{st.get('id')}({st.get('type')})" for st in steps
                             if isinstance(st, dict)) if steps else ""),
    ]
    if include_steps and steps:
        # The whole point is to be able to feed this straight back into
        # update_workflow, so the steps are returned complete rather than
        # truncated -- pass include_steps=False when only the flags are wanted.
        lines.append("steps_json:")
        lines.append(json.dumps(steps, ensure_ascii=False))
    if defn.on_finish:
        lines.append("on_finish_json:")
        lines.append(json.dumps(defn.on_finish, ensure_ascii=False))
    return "\n".join(lines)


# Shared company memory (gbrain) access levels, for agents and workflows.
_BRAIN_ACCESS_LEVELS = ("none", "read", "write")


def _invalid_brain_access(value: str) -> str:
    return f"Invalid brain_access '{value}'. Must be one of: {', '.join(_BRAIN_ACCESS_LEVELS)}."


def _parse_brain_write_prefixes(value: Any) -> tuple[list[str] | None, str | None]:
    """Parse ``brain_write_prefixes`` (list or comma-separated string).

    Returns ``(prefixes, None)`` with each prefix normalized to ``a/b/`` form,
    or ``(None, error)`` when one of them is unsafe or too broad. Whether a
    prefix actually takes effect is decided at run time by the operator
    allowlist ``GBRAIN_WRITE_PREFIXES_ALLOWED``.
    """
    from app.core.config import normalize_brain_write_prefix

    if value is None:
        return [], None
    if isinstance(value, str):
        items = value.split(",")
    elif isinstance(value, (list, tuple)):
        items = list(value)
    else:
        return None, "brain_write_prefixes must be a list of strings or a comma-separated string."
    out: list[str] = []
    for item in items:
        if isinstance(item, str) and not item.strip():
            continue
        normalized = normalize_brain_write_prefix(item)
        if normalized is None:
            return None, (
                f"Invalid brain_write_prefixes entry {item!r}: needs at least two "
                "slug segments (e.g. 'kb/initiatives/'), no '..', '.', "
                "empty segments or backslashes."
            )
        if normalized not in out:
            out.append(normalized)
    return out, None


def _parse_on_finish(on_finish_json: str, workflow_id: str, steps: list[Any]) -> tuple[list[dict[str, Any]] | None, str]:
    """The ``on_finish`` steps from a tool argument, checked like the REST API does."""
    from app.infrastructure.orchestration.on_finish import OnFinishConfigError, validate_on_finish
    try:
        raw = json.loads(on_finish_json)
    except json.JSONDecodeError as exc:
        return None, f"Invalid on_finish_json: {exc}"
    try:
        checked = validate_on_finish(
            raw, workflow_id, {str(s.get("id")) for s in steps if isinstance(s, dict)},
        )
    except OnFinishConfigError as exc:
        return None, f"Invalid on_finish: {exc}"
    return checked, ""


@requires(Permission.WRITE)
async def create_workflow(
    deps: ManagementDeps, workflow_id: str, name: str, description: str, steps_json: str,
    use_storage: bool = False, enabled: bool = True, use_meta_llm: bool = True,
    brain_access: str = "none",
    brain_write_prefixes: list[str] | str | None = None,
    fail_on_quota: bool = True,
    on_finish_json: str | None = None,
) -> str:
    if deps.workflow_backend is None:
        return "Workflow creation unavailable: no persistent backend configured."
    if brain_access not in _BRAIN_ACCESS_LEVELS:
        return _invalid_brain_access(brain_access)
    write_prefixes, prefix_err = _parse_brain_write_prefixes(brain_write_prefixes)
    if prefix_err:
        return prefix_err
    try:
        steps = json.loads(steps_json)
    except json.JSONDecodeError as exc:
        return f"Invalid steps_json: {exc}"
    if not isinstance(steps, list):
        return "steps_json must be a JSON array."

    denied = _sandbox_denial(steps)
    if denied:
        return denied
    from app.infrastructure.orchestration.dynamic.node import validate_dynamic_steps
    dynamic_errors = validate_dynamic_steps(steps)
    if dynamic_errors:
        return "Invalid dynamic step: " + "; ".join(dynamic_errors)
    from app.infrastructure.orchestration.pubsub_publish import validate_pubsub_publish_steps
    publish_errors = validate_pubsub_publish_steps(steps)
    if publish_errors:
        return "Invalid pubsub_publish step: " + "; ".join(publish_errors)
    from app.domain.models.mcp_access import validate_mcp_access_steps
    access_errors = validate_mcp_access_steps(steps)
    if access_errors:
        return "Invalid mcp_access: " + "; ".join(access_errors)
    combined_errors = await _combined_errors(deps, steps, workflow_id)
    if combined_errors:
        return "Invalid combined_datasource step: " + "; ".join(combined_errors)

    on_finish: list[dict[str, Any]] = []
    if on_finish_json:
        parsed, on_finish_err = _parse_on_finish(on_finish_json, workflow_id, steps)
        if on_finish_err:
            return on_finish_err
        on_finish = parsed or []

    existing = await deps.workflow_backend.get(workflow_id)
    if existing is not None:
        return f"Workflow '{workflow_id}' already exists. Use update_workflow to modify it."

    from app.application.graph_layout import apply_layout
    from app.application.script_capture import capture_inline_scripts
    from app.application.step_normalization import implicit_edges, normalize_edges
    from app.domain.models.workflow_definition import WorkflowDefinition
    captured = await capture_inline_scripts(workflow_id, steps, deps.script_backend)
    implied = implicit_edges(steps)
    steps = normalize_edges(steps)
    # Nothing coming through this tool carries coordinates, and the canvas's
    # fallback for a step without one ignores the graph -- so the graph is what
    # places them here, once, at the point the definition is written.
    defn = WorkflowDefinition(
        id=workflow_id, name=name, description=description, steps=steps,
        use_storage=use_storage, enabled=enabled, use_meta_llm=use_meta_llm, fail_on_quota=fail_on_quota,
        brain_access=brain_access,
        brain_write_prefixes=write_prefixes or [],
        on_finish=on_finish,
        ui=apply_layout(None, steps),
    )
    await deps.workflow_backend.create(defn)
    if deps.refresh_runner is not None:
        await deps.refresh_runner(workflow_id)
    # Say so when it is created disabled: a workflow that exists but will not
    # start is easy to forget about, and silence here reads as "it is live".
    state_note = "" if enabled else " It is disabled and will not start until enabled."
    storage_note = " Storage is enabled." if use_storage else ""
    return (
        f"Workflow '{workflow_id}' created with {len(steps)} step(s)."
        + state_note + storage_note + _captured_note(captured)
        + _implicit_edge_note(implied)
    )


@requires(Permission.WRITE)
async def update_workflow(
    deps: ManagementDeps,
    workflow_id: str,
    name: str | None = None,
    description: str | None = None,
    steps_json: str | None = None,
    enabled: bool | None = None,
    use_storage: bool | None = None,
    use_meta_llm: bool | None = None,
    relayout: bool = False,
    brain_access: str | None = None,
    brain_write_prefixes: list[str] | str | None = None,
    fail_on_quota: bool | None = None,
    on_finish_json: str | None = None,
) -> str:
    if deps.workflow_backend is None:
        return "Workflow updates unavailable: no persistent backend configured."
    if brain_access is not None and brain_access not in _BRAIN_ACCESS_LEVELS:
        return _invalid_brain_access(brain_access)
    write_prefixes: list[str] | None = None
    if brain_write_prefixes is not None:
        write_prefixes, prefix_err = _parse_brain_write_prefixes(brain_write_prefixes)
        if prefix_err:
            return prefix_err

    resolved, err = await _resolve_workflow_id(deps, workflow_id)
    if err:
        return err
    workflow_id = resolved
    defn = await deps.workflow_backend.get(workflow_id)
    original = defn.model_copy(deep=True) if defn is not None else None
    if defn is None:
        return f"Workflow '{workflow_id}' not found."
    if defn.readonly:
        return f"Workflow '{workflow_id}' is read-only and cannot be modified."

    captured: list[str] = []
    implied: list[tuple[str, str]] = []
    if name is not None:
        defn.name = name
    if description is not None:
        defn.description = description
    if enabled is not None:
        defn.enabled = enabled
    if use_storage is not None:
        defn.use_storage = use_storage
    if use_meta_llm is not None:
        defn.use_meta_llm = use_meta_llm
    if fail_on_quota is not None:
        defn.fail_on_quota = fail_on_quota
    if brain_access is not None:
        defn.brain_access = brain_access  # type: ignore[assignment]
    if write_prefixes is not None:
        defn.brain_write_prefixes = write_prefixes
    if steps_json is not None:
        try:
            steps = json.loads(steps_json)
        except json.JSONDecodeError as exc:
            return f"Invalid steps_json: {exc}"
        if not isinstance(steps, list):
            return "steps_json must be a JSON array."
        denied = _sandbox_denial(steps)
        if denied:
            return denied
        from app.infrastructure.orchestration.dynamic.node import validate_dynamic_steps
        dynamic_errors = validate_dynamic_steps(steps)
        if dynamic_errors:
            return "Invalid dynamic step: " + "; ".join(dynamic_errors)
        from app.infrastructure.orchestration.pubsub_publish import validate_pubsub_publish_steps
        publish_errors = validate_pubsub_publish_steps(steps)
        if publish_errors:
            return "Invalid pubsub_publish step: " + "; ".join(publish_errors)
        from app.domain.models.mcp_access import validate_mcp_access_steps
        access_errors = validate_mcp_access_steps(steps)
        if access_errors:
            return "Invalid mcp_access: " + "; ".join(access_errors)
        combined_errors = await _combined_errors(deps, steps, workflow_id)
        if combined_errors:
            return "Invalid combined_datasource step: " + "; ".join(combined_errors)
        from app.application.graph_layout import apply_layout
        from app.application.script_capture import capture_inline_scripts
        from app.application.step_normalization import implicit_edges, normalize_edges
        captured = await capture_inline_scripts(workflow_id, steps, deps.script_backend)
        implied = implicit_edges(steps)
        defn.steps = normalize_edges(steps)
        # A position already stored was put there by whoever arranged the canvas,
        # so only the new steps are placed unless a relayout was asked for.
        defn.ui = apply_layout(defn.ui, defn.steps, relayout=relayout)
    elif relayout:
        from app.application.graph_layout import apply_layout
        defn.ui = apply_layout(defn.ui, defn.steps, relayout=True)
    if on_finish_json is not None:
        parsed, on_finish_err = _parse_on_finish(on_finish_json, workflow_id, defn.steps or [])
        if on_finish_err:
            return on_finish_err
        defn.on_finish = parsed or []

    repo_refusal = await _repo_guard(repo_items.before_save(deps, "workflow", original, defn))
    if repo_refusal:
        return repo_refusal
    await deps.workflow_backend.update(workflow_id, defn)
    if deps.refresh_runner is not None:
        await deps.refresh_runner(workflow_id)
    state_note = "" if defn.enabled else " It is disabled and will not start."
    return (
        f"Workflow '{workflow_id}' updated." + state_note + _captured_note(captured)
        + _implicit_edge_note(implied)
    )


@requires(Permission.DELETE)
async def delete_workflow(deps: ManagementDeps, workflow_id: str) -> str:
    if deps.workflow_backend is None:
        return "Workflow deletion unavailable: no persistent backend configured."

    resolved, err = await _resolve_workflow_id(deps, workflow_id)
    if err:
        return err
    workflow_id = resolved
    defn = await deps.workflow_backend.get(workflow_id)
    if defn is None:
        return f"Workflow '{workflow_id}' not found."
    if defn.readonly:
        return f"Workflow '{workflow_id}' is read-only and cannot be deleted."
    repo_refusal = await _repo_guard(repo_items.before_delete(deps, "workflow", defn))
    if repo_refusal:
        return repo_refusal

    await deps.workflow_backend.delete(workflow_id)
    deps.registry.remove(workflow_id)
    # Also drops the deleted workflow's cron jobs and Pub/Sub subscriptions —
    # refresh_runner finds no definition and only unregisters.
    if deps.refresh_runner is not None:
        await deps.refresh_runner(workflow_id)
    return f"Workflow '{workflow_id}' deleted."


# ---------------------------------------------------------------------------
# Agent definition tools
# ---------------------------------------------------------------------------

@requires(Permission.READ)
async def list_agents(deps: ManagementDeps) -> str:
    if deps.agent_backend is None:
        return "Agent backend not configured."
    agents = await deps.agent_backend.list()
    if not agents:
        return "No agents found."
    lines = [f"- **{a.id}** ({a.name}): {a.description or '(no description)'}" for a in agents]
    return "\n".join(lines)


@requires(Permission.READ)
async def get_agent(deps: ManagementDeps, agent_id: str) -> str:
    if deps.agent_backend is None:
        return "Agent backend not configured."
    resolved, err = await _resolve_agent_id(deps, agent_id)
    if err:
        return err
    agent = await deps.agent_backend.get(resolved)
    if agent is None:
        return f"Agent '{resolved}' not found."
    import json as _json
    return _json.dumps(agent.model_dump(mode="json"), indent=2, default=str)


# How carrier talks to an agent process: the pi-cloud-agent HTTP poll API,
# or ACP over WebSocket through acp-web-proxy.
_AGENT_PROTOCOLS = ("http-poll", "acp")
_AGENT_RUNTIMES = ("local", "docker", "k8s", "runner", "pool")


async def _resolve_pool(deps: ManagementDeps, pool_id: str):
    """The runtime pool an agent may point at, or an error string.

    Whether the agent's scope fits the pool's is checked on save, like any
    reference (app.application.visibility)."""
    backend = getattr(deps, "runtime_pool_backend", None)
    if backend is None:
        return None, "Runtime pools are not available on this deployment."
    pool = await backend.get(pool_id) if pool_id else None
    if pool is None:
        return None, (f"Runtime pool '{pool_id}' not found." if pool_id
                      else "default_runtime 'pool' needs pool_id (see list_runtime_pools).")
    return pool, None



async def _resolve_runner(deps: ManagementDeps, runner_id: str, acp_agent: str | None):
    """The runner an agent may point at, or an error string (same rules as the REST API)."""
    from app.application.visibility import can_see
    backend = getattr(deps, "runner_backend", None)
    runner = await backend.get_runner(runner_id) if backend is not None and runner_id else None
    if runner is None or not can_see(runner):
        return None, (f"Runner '{runner_id}' not found." if runner_id
                      else "default_runtime 'runner' needs runner_id (see the Runners panel).")
    if acp_agent and acp_agent not in runner.agents:
        return None, f"Runner '{runner.name}' does not offer agent '{acp_agent}'."
    return runner, None


@requires(Permission.WRITE)
async def create_agent(
    deps: ManagementDeps,
    agent_id: str,
    name: str,
    description: str = "",
    default_runtime: str = "local",
    agent_input_json: str = "{}",
    protocol: str = "http-poll",
    acp_agent: str | None = None,
    brain_access: str = "none",
    max_concurrency: int | None = None,
    runner_id: str | None = None,
    pool_id: str | None = None,
) -> str:
    if deps.agent_backend is None:
        return "Agent backend not configured."
    if brain_access not in _BRAIN_ACCESS_LEVELS:
        return _invalid_brain_access(brain_access)
    if max_concurrency is not None and (not isinstance(max_concurrency, int) or max_concurrency < 0):
        return "max_concurrency must be a positive integer (0 or omitted = no limit)."
    if protocol not in _AGENT_PROTOCOLS:
        return f"Invalid protocol '{protocol}'. Must be one of: {', '.join(_AGENT_PROTOCOLS)}."
    import json as _json
    try:
        agent_input = _json.loads(agent_input_json)
        if not isinstance(agent_input, dict):
            return "agent_input_json must be a JSON object."
    except Exception as e:
        return f"Invalid agent_input_json: {e}"
    if default_runtime not in _AGENT_RUNTIMES:
        return f"Invalid default_runtime '{default_runtime}'. Must be one of: {', '.join(_AGENT_RUNTIMES)}."
    runner = None
    pool = None
    if default_runtime == "runner":
        runner, err = await _resolve_runner(deps, runner_id or "", acp_agent or None)
        if err:
            return err
        protocol = "acp"  # runner agents always speak ACP
    elif default_runtime == "pool":
        pool, err = await _resolve_pool(deps, pool_id or "")
        if err:
            return err
        protocol = "acp"  # pool members are runner agents
        acp_agent = None  # the member decides
    existing = await deps.agent_backend.get(agent_id)
    if existing is not None:
        return f"Agent '{agent_id}' already exists. Use update_agent to modify it."
    from app.domain.models.agent_definition import AgentDefinition
    new_agent = AgentDefinition(
        id=agent_id,
        name=name,
        description=description,
        default_runtime=default_runtime,
        agent_input=agent_input,
        protocol=protocol,
        acp_agent=(acp_agent or None) if protocol == "acp" else None,
        brain_access=brain_access,
        max_concurrency=max_concurrency or None,
        runner_id=runner.id if runner is not None else None,
        pool_id=pool.id if pool is not None else None,
    )
    await deps.agent_backend.create(new_agent)
    return f"Agent '{agent_id}' created."


@requires(Permission.WRITE)
async def update_agent(
    deps: ManagementDeps,
    agent_id: str,
    name: str = None,
    description: str = None,
    default_runtime: str = None,
    agent_input_json: str = None,
    protocol: str = None,
    acp_agent: str = None,
    addons_json: str = None,
    brain_access: str = None,
    max_concurrency: int = None,
    runner_id: str = None,
    pool_id: str = None,
) -> str:
    if deps.agent_backend is None:
        return "Agent backend not configured."
    if brain_access is not None and brain_access not in _BRAIN_ACCESS_LEVELS:
        return _invalid_brain_access(brain_access)
    if max_concurrency is not None and (not isinstance(max_concurrency, int) or max_concurrency < 0):
        return "max_concurrency must be a positive integer (0 = no limit)."
    if protocol is not None and protocol not in _AGENT_PROTOCOLS:
        return f"Invalid protocol '{protocol}'. Must be one of: {', '.join(_AGENT_PROTOCOLS)}."
    resolved, err = await _resolve_agent_id(deps, agent_id)
    if err:
        return err
    existing = await deps.agent_backend.get(resolved)
    if existing is None:
        return f"Agent '{resolved}' not found."
    if existing.builtin:
        return f"Agent '{resolved}' is built into carrier and cannot be changed; create your own agent instead."
    import json as _json
    # Partial update — only mutate provided fields
    updated = existing.model_copy()
    if name is not None:
        updated.name = name
    if description is not None:
        updated.description = description
    if runner_id is not None and runner_id != (updated.runner_id or ""):
        if runner_id == "":
            updated.runner_id = None
        else:
            runner, err = await _resolve_runner(
                deps, runner_id, acp_agent if acp_agent is not None else updated.acp_agent)
            if err:
                return err
            updated.runner_id = runner.id
            updated.protocol = "acp"  # type: ignore[assignment]
    if pool_id is not None and pool_id != (updated.pool_id or ""):
        if pool_id == "":
            updated.pool_id = None
        else:
            pool, err = await _resolve_pool(deps, pool_id)
            if err:
                return err
            updated.pool_id = pool.id
            updated.protocol = "acp"  # type: ignore[assignment]
    if default_runtime is not None:
        if default_runtime not in _AGENT_RUNTIMES:
            return f"Invalid default_runtime '{default_runtime}'. Must be one of: {', '.join(_AGENT_RUNTIMES)}."
        if default_runtime == "runner" and not updated.runner_id:
            return "default_runtime 'runner' needs a connected machine: approve one in the Runners panel."
        if default_runtime == "pool" and not updated.pool_id:
            return "default_runtime 'pool' needs pool_id (see list_runtime_pools)."
        updated.default_runtime = default_runtime
    if updated.default_runtime == "runner" and not updated.runner_id:
        return "An agent with default_runtime 'runner' needs runner_id."
    if updated.default_runtime == "pool":
        if not updated.pool_id:
            return "An agent with default_runtime 'pool' needs pool_id."
        updated.protocol = "acp"  # type: ignore[assignment]
        updated.acp_agent = None
    if addons_json is not None:
        # The whole list, like the REST API's `addons`: [] clears them.
        from pydantic import TypeAdapter, ValidationError

        from app.domain.models.agent_addon import AnyAgentAddon
        try:
            updated.addons = TypeAdapter(list[AnyAgentAddon]).validate_json(addons_json)
        except ValidationError as e:
            return f"Invalid addons_json: {e}"
    if agent_input_json is not None:
        try:
            agent_input = _json.loads(agent_input_json)
            if not isinstance(agent_input, dict):
                return "agent_input_json must be a JSON object."
            updated.agent_input = agent_input
        except Exception as e:
            return f"Invalid agent_input_json: {e}"
    if protocol is not None:
        updated.protocol = protocol  # type: ignore[assignment]
        if protocol != "acp":
            updated.acp_agent = None
    if acp_agent is not None:
        # "" clears it (the proxy's default agent).
        updated.acp_agent = acp_agent or None
    if brain_access is not None:
        updated.brain_access = brain_access  # type: ignore[assignment]
    if max_concurrency is not None:
        updated.max_concurrency = max_concurrency or None
    repo_refusal = await _repo_guard(repo_items.before_save(deps, "agent", existing, updated))
    if repo_refusal:
        return repo_refusal
    await deps.agent_backend.update(resolved, updated)
    return f"Agent '{resolved}' updated."


@requires(Permission.READ)
async def list_agent_concurrency(deps: ManagementDeps, key: str | None = None) -> str:
    """Holders and queue of every concurrency-limited agent runtime the caller can see."""
    import json as _json

    from app.application.concurrency import describe_for_caller
    entries = await describe_for_caller(
        agent_backend=deps.agent_backend, runner_backend=deps.runner_backend,
        workflow_backend=deps.workflow_backend, key=key or None,
    )
    if not entries:
        return "No agent runtime has a concurrency limit, holders or waiters."
    return _json.dumps(entries, indent=2, default=str)


@requires(Permission.WRITE)
async def update_runner_concurrency(
    deps: ManagementDeps, runner_id: str, agent: str, max_concurrency: int,
) -> str:
    """Cap how many runs of one agent of a runner execute at once (0 = no cap)."""
    from app.application.concurrency import merge_agent_concurrency
    from app.application.visibility import can_edit, can_see
    if deps.runner_backend is None:
        return "Runners are not available."
    runner = await deps.runner_backend.get_runner(runner_id)
    if runner is None or not can_see(runner):
        return f"Runner '{runner_id}' not found."
    if not isinstance(max_concurrency, int) or max_concurrency < 0:
        return "max_concurrency must be a positive integer (0 = no cap)."
    try:
        merged = merge_agent_concurrency(runner.agent_concurrency, {agent: max_concurrency})
    except ValueError as exc:
        return str(exc)
    name = runner.name or runner.id
    if merged != runner.agent_concurrency:
        if not can_edit(runner):
            return f"You may not change the concurrency limits of runner '{name}'."
        if runner.source is not None:
            return f"Runner '{name}' is managed by repository '{runner.source.repo_name}': change its limits in git."
        await deps.runner_backend.update_runner(runner.id, {"agent_concurrency": merged})
    cap = merged.get(agent.strip())
    if cap:
        return f"Runner '{name}': agent '{agent.strip()}' runs at most {cap} at once."
    return f"Runner '{name}': agent '{agent.strip()}' has no concurrency cap."


@requires(Permission.READ)
async def list_runner_versions(deps: ManagementDeps) -> str:
    """The default acp-web-proxy release and, per visible runner, its version, target and update state."""
    import json as _json

    from app.application import runner_updates
    from app.application.runners import get_runner_hub
    from app.application.visibility import can_see
    if deps.runner_backend is None:
        return "Runners are not available."
    default = await deps.runner_backend.get_default_proxy()
    hub = get_runner_hub()
    runners = sorted((r for r in await deps.runner_backend.list_runners() if can_see(r)), key=lambda r: (r.name or r.id).lower())
    from app.application import proxy_releases
    from app.core.config import get_settings
    settings = get_settings()
    return _json.dumps({
        "default": default.model_dump(mode="json") if default else None,
        "auto_update": {
            "enabled": settings.proxy_auto_update_enabled,
            "last_check": await proxy_releases.status(deps.runner_backend),
        },
        "runners": [{"id": r.id, "name": r.name, "online": hub.is_online(r.id), **runner_updates.summary(r, default)} for r in runners],
    }, indent=2, default=str)


@requires(Permission.WRITE)
async def set_runner_auto_update(deps: ManagementDeps, runner_id: str, enabled: bool) -> str:
    """Turn following new acp-web-proxy releases on or off for one runner."""
    from app.application import runner_updates
    from app.application.visibility import can_manage, can_see
    if deps.runner_backend is None:
        return "Runners are not available."
    runner = await deps.runner_backend.get_runner(runner_id)
    if runner is None or not can_see(runner):
        return f"Runner '{runner_id}' not found."
    if not can_manage(runner):
        return f"Only the owner of runner '{runner.name or runner_id}' may change how it updates."
    await deps.runner_backend.update_runner(runner_id, {"proxy_auto_update": bool(enabled)})
    name = runner.name or runner_id
    if not enabled:
        return f"Runner '{name}': auto-update off; it keeps its version unless given a release of its own."
    return f"Runner '{name}': auto-update on; " + await runner_updates.request_update(deps.runner_backend, runner_id)


@requires(Permission.WRITE)
async def set_runner_proxy_version(
    deps: ManagementDeps, ref: str = "", sha: str = "", runner_id: str = "", clear: bool = False,
) -> str:
    """Set the acp-web-proxy release one runner (or, without runner_id, every runner by default) should run."""
    import json as _json

    from app.application import runner_updates
    from app.application.runners import utcnow
    from app.application.visibility import can_manage, can_see
    from app.core.config import get_settings
    from app.infrastructure.auth.authorization import get_current_subject
    if deps.runner_backend is None:
        return "Runners are not available."
    subject = get_current_subject()
    ids: list[str] | None = None
    if runner_id:
        runner = await deps.runner_backend.get_runner(runner_id)
        if runner is None or not can_see(runner):
            return f"Runner '{runner_id}' not found."
        if not can_manage(runner):
            return f"Only the owner of runner '{runner.name or runner_id}' may update it."
        ids = [runner_id]
    elif missing_permission(Permission.ADMIN) is not None and not (subject is not None and subject.is_super_admin):
        return _refusal(Permission.ADMIN)
    target = None
    if not clear:
        if not ref:
            return "Give ref (a release tag like v0.5.0), or clear=true to remove the target."
        try:
            tag, commit = await runner_updates.resolve_ref(ref, sha or None, repo=get_settings().acp_proxy_repo)
        except runner_updates.UpdateError as exc:
            return str(exc)
        target = runner_updates.ProxyRef(ref=tag, sha=commit, set_by=subject.id if subject else None, set_at=utcnow())
    asked = await runner_updates.set_target(deps.runner_backend, target, ids)
    where = f"runner '{runner_id}'" if runner_id else "the default (runners without their own target)"
    head = f"Target of {where}: {target.ref} ({target.sha})." if target else f"Target of {where} cleared."
    return head + ("\nAsked: " + _json.dumps(asked) if asked else "")


@requires(Permission.WRITE)
async def retry_runner_update(deps: ManagementDeps, runner_id: str) -> str:
    """Ask a runner again to move to its target acp-web-proxy release."""
    from app.application import runner_updates
    from app.application.visibility import can_manage, can_see
    if deps.runner_backend is None:
        return "Runners are not available."
    runner = await deps.runner_backend.get_runner(runner_id)
    if runner is None or not can_see(runner):
        return f"Runner '{runner_id}' not found."
    if not can_manage(runner):
        return f"Only the owner of runner '{runner.name or runner_id}' may update it."
    return f"Runner '{runner.name or runner_id}': " + await runner_updates.request_update(deps.runner_backend, runner_id, force=True)


@requires(Permission.DELETE)
async def delete_agent(deps: ManagementDeps, agent_id: str) -> str:
    if deps.agent_backend is None:
        return "Agent backend not configured."
    existing = await deps.agent_backend.get(agent_id)
    if existing is None:
        return f"Agent '{agent_id}' not found. Use list_agents to see available agents."
    if existing.builtin:
        return f"Agent '{agent_id}' is built into carrier and cannot be deleted."
    repo_refusal = await _repo_guard(repo_items.before_delete(deps, "agent", existing))
    if repo_refusal:
        return repo_refusal
    await deps.agent_backend.delete(agent_id)
    return f"Agent '{agent_id}' deleted."


# ---------------------------------------------------------------------------
# Event tools
#
# An event is a Pub/Sub topic a workflow can be triggered by.  Events used to
# be data sources with kind="pubsub"; they are a resource of their own because
# nothing about base URL, auth or operations applies to them.
# ---------------------------------------------------------------------------

@requires(Permission.READ)
async def list_events(deps: ManagementDeps) -> str:
    """List the events (Pub/Sub topics) workflows can be triggered by."""
    if deps.event_backend is None:
        return "Event backend not configured."
    events = await deps.event_backend.list()
    if not events:
        return "No events found."
    return "\n".join(
        f"- **{e.id}** ({e.name or e.id}): {e.description or '(no description)'} — "
        f"topic: {e.topic or '(unset)'}, "
        f"subscription: {e.subscription or '(created on first use)'}"
        for e in events
    )


@requires(Permission.WRITE)
async def create_event(
    deps: ManagementDeps,
    event_id: str,
    name: str,
    topic: str,
    event_schema_json: str = "",
    subscription: str = "",
    project_id: str = "",
    description: str = "",
) -> str:
    """Register a Pub/Sub topic as a reusable event.

    An event exists so ``pubsub`` trigger steps can point at
    ``event: <event_id>`` instead of repeating topic, schema and subscription
    in every workflow.  Leave *subscription* empty to have one created (and
    saved back here) the first time a workflow subscribes.
    """
    if deps.event_backend is None:
        return "Event creation unavailable: no persistent backend configured."
    if not topic.strip():
        return "An event needs a topic."
    event_schema: dict | None = None
    if event_schema_json:
        try:
            event_schema = json.loads(event_schema_json)
        except json.JSONDecodeError as exc:
            return f"Invalid event_schema_json: {exc}"
        if not isinstance(event_schema, dict):
            return "event_schema_json must be a JSON object."

    existing = await deps.event_backend.get(event_id)
    if existing is not None:
        return f"Event '{event_id}' already exists. Use update_event to modify it."
    clash = await deps.event_backend.get_by_name(name) if name else None
    if clash is not None:
        return (
            f"An event named '{name}' already exists (id '{clash.id}'). "
            "Pick another name, or use update_event to change that one."
        )

    from app.domain.models.event_definition import EventDefinition
    try:
        defn = EventDefinition.model_validate({
            "id": event_id,
            "name": name,
            "description": description,
            "topic": topic.strip(),
            "subscription": subscription.strip(),
            "project_id": project_id.strip(),
            "event_schema": event_schema,
        })
    except Exception as exc:
        return f"Invalid event definition: {exc}"

    await deps.event_backend.create(defn)
    return (
        f"Event '{event_id}' created for topic '{topic}'"
        + (f" using subscription '{subscription}'." if subscription else " (subscription created on first use).")
    )


@requires(Permission.WRITE)
async def update_event(
    deps: ManagementDeps,
    event_id: str,
    name: str | None = None,
    description: str | None = None,
    topic: str | None = None,
    subscription: str | None = None,
    project_id: str | None = None,
    event_schema_json: str | None = None,
) -> str:
    """Change an existing event; omitted fields keep their stored value."""
    if deps.event_backend is None:
        return "Event updates unavailable: no persistent backend configured."
    resolved, err = await _resolve_event_id(deps, event_id)
    if err:
        return err
    existing = await deps.event_backend.get(resolved)
    if existing is None:
        return f"Event '{resolved}' not found."

    payload = existing.model_dump(mode="json")
    if name is not None:
        clash = await deps.event_backend.get_by_name(name)
        if clash is not None and clash.id != resolved:
            return f"An event named '{name}' already exists (id '{clash.id}')."
        payload["name"] = name
    if description is not None:
        payload["description"] = description
    if topic is not None:
        payload["topic"] = topic.strip()
    if subscription is not None:
        payload["subscription"] = subscription.strip()
    if project_id is not None:
        payload["project_id"] = project_id.strip()
    if event_schema_json is not None:
        try:
            event_schema = json.loads(event_schema_json)
        except json.JSONDecodeError as exc:
            return f"Invalid event_schema_json: {exc}"
        if not isinstance(event_schema, dict):
            return "event_schema_json must be a JSON object."
        payload["event_schema"] = event_schema

    if not (payload.get("topic") or "").strip():
        return "An event needs a topic."

    from app.domain.models.event_definition import EventDefinition
    try:
        defn = EventDefinition.model_validate(payload)
    except Exception as exc:
        return f"Invalid event definition: {exc}"

    await deps.event_backend.update(resolved, defn)
    return f"Event '{resolved}' updated."


@requires(Permission.DELETE)
async def delete_event(deps: ManagementDeps, event_id: str) -> str:
    """Delete an event. Workflow steps still pointing at it stop resolving."""
    if deps.event_backend is None:
        return "Event deletion unavailable: no persistent backend configured."
    resolved, err = await _resolve_event_id(deps, event_id)
    if err:
        return err
    existing = await deps.event_backend.get(resolved)
    if existing is None:
        return f"Event '{resolved}' not found."
    await deps.event_backend.delete(resolved)
    return f"Event '{resolved}' deleted."


# ---------------------------------------------------------------------------
# Data source tools
# ---------------------------------------------------------------------------

# --------------------------------------------------------------------------
# Script library
#
# `python` steps reference reusable scripts by `script_id`, and create_workflow
# captures inline bodies into the library automatically -- so the library fills
# up on its own but, until now, could only be read or emptied through the UI.
# Dead scripts from deleted workflows had no way out at all.
# --------------------------------------------------------------------------

@requires(Permission.READ)
async def list_scripts(deps: ManagementDeps) -> str:
    """List the Python scripts in the library that `python` steps can reference.

    Shows each script's size rather than its body: a library holding a few
    thousand-line scripts would otherwise flood the reply.
    """
    if deps.script_backend is None:
        return "Script library not configured."
    scripts = await deps.script_backend.list()
    if not scripts:
        return "No scripts found."
    return "\n".join(
        f"- **{sc.id}** ({sc.name or sc.id}): {sc.description or '(no description)'} — "
        f"{len(sc.code)} chars, {len(sc.code.splitlines())} lines"
        for sc in sorted(scripts, key=lambda x: x.id)
    )


@requires(Permission.READ)
async def get_script(deps: ManagementDeps, script_id: str, include_code: bool = True) -> str:
    """Read one script from the library.

    Args:
        script_id: The script id or its display name.
        include_code: Set False for just the metadata, when the body would be
            too long to be worth returning.
    """
    resolved, err = await _resolve_script_id(deps, script_id)
    if err:
        return err
    script = await deps.script_backend.get(resolved)
    if script is None:
        return f"Script '{script_id}' not found."
    head = (
        f"Script: {script.id}\nName: {script.name or '(unnamed)'}\n"
        f"Description: {script.description or '(none)'}\n"
        f"Size: {len(script.code)} chars, {len(script.code.splitlines())} lines"
    )
    if not include_code:
        return head
    return head + "\n--- code ---\n" + script.code


@requires(Permission.WRITE)
async def create_script(
    deps: ManagementDeps, script_id: str, name: str, code: str, description: str = ""
) -> str:
    """Add a Python script to the library so `python` steps can reference it.

    Args:
        script_id: Unique kebab-case identifier (e.g. "deadline-compute").
        name: Human-readable display name, unique within the library.
        code: The script body. It runs with a `state` dict in scope and must set
            `output`; it cannot import project modules, so it has to be
            self-contained.
        description: What the script does — shown in the library and node picker.
    """
    if deps.script_backend is None:
        return "Script library not configured."
    existing = await deps.script_backend.get(script_id)
    if existing is not None:
        return (
            f"Script '{script_id}' already exists ({len(existing.code)} chars). "
            f"Use update_script to change it."
        )
    from app.domain.models.script_definition import ScriptDefinition
    defn = ScriptDefinition(
        id=script_id, name=name, description=description or None, code=code
    )
    await deps.script_backend.create(defn)
    return (
        f"Script '{script_id}' created ({len(code)} chars, "
        f"{len(code.splitlines())} lines)."
    )


@requires(Permission.WRITE)
async def update_script(
    deps: ManagementDeps,
    script_id: str,
    name: str | None = None,
    code: str | None = None,
    description: str | None = None,
) -> str:
    """Change a script in the library; omitted fields keep their stored value.

    Args:
        script_id: The script id or its display name.
        name: New display name (omit to keep current).
        code: New body (omit to keep current).
        description: New description (omit to keep current).
    """
    resolved, err = await _resolve_script_id(deps, script_id)
    if err:
        return err
    script = await deps.script_backend.get(resolved)
    if script is None:
        return f"Script '{script_id}' not found."
    before = len(script.code)
    if name is not None:
        script.name = name
    if description is not None:
        script.description = description
    if code is not None:
        script.code = code
    await deps.script_backend.update(resolved, script)
    # Report the size change: a script that silently became empty, or shrank by
    # half, is worth noticing at the point of the edit.
    delta = f" ({before} -> {len(script.code)} chars)" if code is not None else ""
    return f"Script '{resolved}' updated{delta}."


@requires(Permission.DELETE)
async def delete_script(deps: ManagementDeps, script_id: str) -> str:
    """Remove a script from the library.

    Refuses while a workflow still references it: deleting one out from under a
    `python` step turns that step into a runtime failure with a confusing
    message, and the reference is cheap to check first.

    Args:
        script_id: The script id or its display name.
    """
    resolved, err = await _resolve_script_id(deps, script_id)
    if err:
        return err
    if deps.workflow_backend is not None:
        users = []
        for wf in await deps.workflow_backend.list():
            for step in wf.steps or []:
                if isinstance(step, dict) and step.get("script_id") == resolved:
                    users.append(f"{wf.id}:{step.get('id')}")
        if users:
            return (
                f"Script '{resolved}' is still referenced by {', '.join(users)}. "
                f"Point those steps elsewhere first, or delete the workflow."
            )
    await deps.script_backend.delete(resolved)
    return f"Script '{resolved}' deleted."


@requires(Permission.READ)
async def get_event(deps: ManagementDeps, event_id: str) -> str:
    """Read one event in full, including its payload schema.

    list_events deliberately omits the schema; without this there was no way to
    see what an event actually validates against.

    Args:
        event_id: The event id or its display name.
    """
    resolved, err = await _resolve_event_id(deps, event_id)
    if err:
        return err
    event = await deps.event_backend.get(resolved)
    if event is None:
        return f"Event '{event_id}' not found."
    lines = [
        f"Event: {event.id}",
        f"Name: {event.name or '(unnamed)'}",
        f"Topic: {event.topic or '(unset)'}",
        f"Subscription: {event.subscription or '(created on first use)'}",
        f"Project: {event.project_id or '(backend default)'}",
        f"Description: {event.description or '(none)'}",
    ]
    if event.event_schema:
        lines.append("Schema: " + json.dumps(event.event_schema, ensure_ascii=False))
    else:
        lines.append("Schema: (none — every message is accepted)")
    return "\n".join(lines)


@requires(Permission.READ)
async def get_datasource(deps: ManagementDeps, source_id: str) -> str:
    """Read one data source in full: auth type, and every operation's shape.

    list_datasources gives only operation names, so the paths, params, templates
    and mappings were previously invisible from here -- which also made
    update_datasource dangerous, since it replaces the whole operation list and
    there was no way to read the current one back first.

    Secrets are never returned: the auth block is reported by type only.

    Args:
        source_id: The data source id or its display name.
    """
    resolved, err = await _resolve_datasource_id(deps, source_id)
    if err:
        return err
    source = await deps.data_source_backend.get(resolved)
    if source is None:
        return f"Data source '{source_id}' not found."
    lines = [
        f"Data source: {source.id}",
        f"Name: {source.name or '(unnamed)'}",
        f"Kind: {source.kind}",
        f"Base URL: {source.base_url or '(unset)'}",
        f"Auth: {getattr(source.auth, 'type', 'none')} (secret values not shown)",
        f"Timeout: {source.timeout_seconds}s, retries: {source.retries.attempts}",
        f"Operations ({len(source.operations)}):",
    ]
    for op in source.operations:
        detail = {
            "name": op.name,
            "method": op.method,
            "description": op.description,
            "path": op.path,
            "query": (op.query[:200] + "…") if op.query and len(op.query) > 200 else op.query,
            "variables": op.variables,
            # Reported because update_datasource replaces the whole operation
            # list: an operation read back without its query_params would lose
            # the arguments its API takes in the query string of a write.
            "query_params": op.query_params,
            "params": [
                {"name": p.name, "type": p.type, "required": p.required} for p in op.params
            ],
            "destructive": op.destructive,
            "mapping": op.mapping,
            "paginate": op.paginate.model_dump() if op.paginate else None,
            "retries": op.retries.model_dump() if op.retries else None,
        }
        lines.append("  " + json.dumps({k: v for k, v in detail.items() if v is not None},
                                       ensure_ascii=False))
    return "\n".join(lines)


@requires(Permission.READ)
async def list_datasources(deps: ManagementDeps) -> str:
    if deps.data_source_backend is None:
        return "Data source backend not configured."
    sources = await deps.data_source_backend.list()
    if not sources:
        return "No data sources found."
    lines = []
    for s in sources:
        detail = "operations: " + (", ".join(op.name for op in s.operations) or "(no operations)")
        lines.append(
            f"- **{s.id}** ({s.name or s.id}, {s.kind}): "
            f"{s.description or '(no description)'} — {detail}"
        )
    return "\n".join(lines)


def _google_subject_error(auth: Any) -> str | None:
    """Why a ``google`` auth block is unusable, as a tool-reply string.

    Thin wrapper over
    ``app.infrastructure.auth.google_token_provider.check_impersonate_subject``
    so the MCP write paths enforce the same restriction as the REST ones: a
    ``google`` block may name only the service account
    ``GOOGLE_IMPERSONATE_SA`` points at, because the backend can impersonate
    every account it has been granted token-creator on and the auth block is
    caller-supplied.
    """
    from app.infrastructure.auth.google_token_provider import (
        check_impersonate_subject,
    )
    return check_impersonate_subject(auth)


async def _definition_url_error(defn: Any) -> str | None:
    """Save-time egress check of a data source's base_url (metadata / private)."""
    from app.infrastructure.net.egress import definition_url_error
    return await definition_url_error(defn.kind, defn.base_url)


def _resolved_auth(auth: Any, target_url: str | None) -> tuple[Any, str | None]:
    """Resolve an auth block's ``from_config`` reference, or say why it cannot.

    The MCP surface honours ``from_config`` for the same reason the REST one
    does, only more so: a caller here is usually an agent or a Claude session,
    and without this it would have to read the real secret out of Secret
    Manager and paste it into the tool call to create an authenticated source
    at all. With it the secret never leaves the backend.
    """
    from app.infrastructure.auth.config_secrets import (
        AuthFromConfigError,
        resolve_auth_from_config,
    )
    try:
        return resolve_auth_from_config(auth, target_url=target_url), None
    except AuthFromConfigError as exc:
        return auth, str(exc)


@requires(Permission.READ)
async def resolve_google_file(deps: ManagementDeps, ref: str) -> str:
    """Resolve a Google Drive URL / file id and report whether we can reach it.

    Same check the editor's Verify button makes, so an agent can attach a
    spreadsheet by URL the way a person does: the document has to be shared
    with the backend's service account, and only the backend can find out
    whether it is.
    """
    from app.core.config import get_settings
    from app.infrastructure.datasources.google_sheets import (
        resolve_google_file as _resolve,
    )
    result = await _resolve(ref, get_settings())
    if result.get("status") != "ok":
        return f"{result.get('status')}: {result.get('error')}"
    return "\n".join([
        f"File id: {result['file_id']}",
        f"Name: {result['name'] or '(untitled)'}",
        f"Type: {result['mime_type']}",
        f"Writable: {'yes' if result['can_edit'] else 'no (shared read-only)'}",
    ])


@requires(Permission.WRITE)
async def create_google_sheets_datasource(
    deps: ManagementDeps,
    source_id: str = "google-sheets",
    name: str = "Google Sheets",
    description: str = "",
) -> str:
    """Create the Google Sheets data source with its Sheets v4 operations.

    The operation templates come from code
    (``app.infrastructure.datasources.google_sheets``) rather than being
    retyped, so this and the editor's "Google Sheets" preset produce the same
    source.  Writes are gated behind approval and default to ``RAW`` values.
    """
    if deps.data_source_backend is None:
        return "Data source creation unavailable: no persistent backend configured."

    from app.core.config import get_settings
    from app.domain.models.data_source_definition import (
        DataSourceDefinition,
        validate_operations,
    )
    from app.infrastructure.datasources.google_sheets import google_sheets_template

    settings = get_settings()
    template = google_sheets_template(settings)
    if not template["service_account"]:
        return (
            "Google auth is not configured on this backend — set "
            "GOOGLE_IMPERSONATE_SA to the service account spreadsheets are "
            "shared with, then create the source."
        )

    existing = await deps.data_source_backend.get(source_id)
    if existing is not None:
        return f"Data source '{source_id}' already exists. Use update_datasource to modify it."

    try:
        defn = DataSourceDefinition.model_validate({
            "id": source_id,
            "name": name or template["name"],
            "description": description or template["description"],
            "kind": template["kind"],
            "base_url": template["base_url"],
            "auth": template["auth"],
            "operations": template["operations"],
        })
        validate_operations(defn)
    except Exception as exc:
        return f"Invalid data source definition: {exc}"
    url_error = await _definition_url_error(defn)
    if url_error:
        return url_error

    await deps.data_source_backend.create(defn)
    await _publish_datasources(deps)
    return (
        f"Data source '{source_id}' created with {len(defn.operations)} "
        f"operation(s): {', '.join(op.name for op in defn.operations)}. "
        f"Share each spreadsheet with {template['service_account']} "
        "(Editor, for writes) before calling it."
    )


# ---------------------------------------------------------------------------
# Sheet bindings
#
# Same operations as the REST routes in app/api/routes/datasources.py, and the
# same two validation layers: the pydantic shape, then validate_bindings (an
# unknown column, a mode missing its required field).  An agent authoring a
# binding must not have an easier time than a person authoring one in the form
# -- a binding is what makes a write land on the right cells, and it is checked
# the same way whichever surface wrote it.
# ---------------------------------------------------------------------------

async def _binding_source(deps: ManagementDeps, source_id: str):
    """``(source, None)`` or ``(None, error_str)`` for a binding tool."""
    if deps.data_source_backend is None:
        return None, "Data source backend not configured."
    resolved, err = await _resolve_datasource_id(deps, source_id)
    if err:
        return None, err
    source = await deps.data_source_backend.get(resolved)
    if source is None:
        return None, f"Data source '{resolved}' not found."
    # A stored `google` auth block naming a foreign principal is refused here
    # too: this is the surface that would mint the token from it.
    subject_error = _google_subject_error(
        source.auth.model_dump(mode="json") if source.auth else None
    )
    if subject_error:
        return None, subject_error
    return source, None


def _render_binding(binding: Any) -> str:
    payload = binding.model_dump(mode="json")
    return json.dumps(payload, ensure_ascii=False)


def _tier_line(binding: Any) -> str:
    """One line saying whether a binding holds generated code, and its state.

    Tier is an outcome, never a setting: it is answered by looking at whether
    the binding carries a transform. An agent reading a binding back has to be
    told this without asking -- "deterministic form" and "code a model wrote"
    are very different things to be about to run.
    """
    from app.application.sheet_compute_service import compute_status

    status = compute_status(binding)
    if not status["generated"]:
        return "tier 1: mapped declaratively, deterministic, no code."

    golden = status.get("golden") or {}
    age = golden.get("verified_days_ago")
    verified = (
        f"last verified {age:.1f}d ago" if isinstance(age, (int, float))
        else "never verified"
    )
    flags = []
    if not status["activated"]:
        flags.append("NOT ACTIVATED (compiled but switched off)")
    if status["stale"]:
        flags.append(f"STALE ({status['stale_reason']})")
    if status["edited_by_human"]:
        flags.append("edited by hand — will not be regenerated")
    tail = ("; " + "; ".join(flags)) if flags else ""
    return (
        f"tier 2: GENERATED CODE ({status['script_id']}, model "
        f"{status['model_id'] or 'unknown'}), {verified}{tail}. "
        f"Instruction: {status['instruction'] or '(none)'}"
    )


# ---------------------------------------------------------------------------
# Tier 2: generated transforms
# ---------------------------------------------------------------------------
# Every rule these enforce lives in app.application.sheet_compute_service, so
# this surface, the REST API and the chat agent cannot differ on any of them --
# which is the failure worth designing against, because a caller who finds one
# lenient surface stops using the strict one.
#
# Permission tiers follow the rest of the datasource tooling: reading is READ,
# mutating is WRITE. On top of that, the three tools that *store executable
# code* (compile, edit, activate) additionally require ADMIN, raised from
# inside the service by auth.sandbox_guard.assert_generated_code_allowed. WRITE
# gets you to the tool; ADMIN is what lets it save code nobody has read yet.


def _compute_deps(deps: ManagementDeps) -> dict[str, Any]:
    """The persistence and publication hooks the tier-2 service takes."""
    return {
        "backend": deps.data_source_backend,
        "script_backend": deps.script_backend,
        "publish": lambda: _publish_datasources(deps),
    }


def _render_compute_result(result: dict[str, Any], *, code: bool = True) -> str:
    """A tier-2 service result as text an agent can act on."""
    status = result.get("status")
    name = result.get("binding") or "?"

    if status == "needs":
        lines = [
            f"Binding '{name}': the instruction is ambiguous about the data, so "
            "nothing was generated. Answer these and call compile again with "
            "the answers (the exact question text is the key):",
        ]
        for need in result.get("needs") or []:
            options = ", ".join(need.get("options") or []) or "(free text)"
            lines.append(f"- {need['question']}\n  options: {options}")
        return "\n".join(lines)

    if status == "stale":
        return (
            f"Binding '{name}' is now STALE and switched off: "
            f"{result.get('error')}"
        )

    compute = result.get("compute") or {}
    lines = [f"Binding '{name}': {status}."]
    if compute:
        lines.append(
            f"script {compute.get('script_id')} (hash {compute.get('content_hash')}), "
            f"activated={compute.get('activated')}, stale={compute.get('stale')}, "
            f"edited_by_human={compute.get('edited_by_human')}"
        )
    if result.get("rationale"):
        lines.append(f"Rationale: {result['rationale']}")
    if "output" in result:
        lines.append(
            "Output on the verification rows: "
            + json.dumps(result["output"], ensure_ascii=False, default=str)[:1500]
        )
    if code and result.get("code"):
        lines.append("Code:\n" + result["code"])
    if status == "ok" and not (compute.get("activated") if compute else True):
        lines.append(
            "It is NOT running yet. Review the code and the output above, then "
            "call activate_sheet_binding_code to switch it on."
        )
    return "\n".join(lines)


async def _compute_call(fn: Any, **kwargs: Any) -> str:
    """Run one tier-2 service call, turning every refusal into tool text."""
    from app.application.sheet_compute_service import ComputeServiceError
    from app.infrastructure.auth.sandbox_guard import GeneratedCodeNotPermittedError

    try:
        result = await fn(**kwargs)
    except GeneratedCodeNotPermittedError as exc:
        return f"Not permitted: {exc}"
    except ComputeServiceError as exc:
        return f"Refused: {exc}"
    if result.get("status") == "error":
        return (
            f"Binding '{result.get('binding')}': compilation failed after "
            f"{result.get('attempts')} attempt(s). The last checker rejection "
            f"was:\n{result.get('error')}"
        )
    return _render_compute_result(result)


@requires(Permission.WRITE)
async def compile_sheet_binding_code(
    deps: ManagementDeps,
    name: str,
    instruction: str = "",
    answers_json: str = "",
    force: bool = False,
    source_id: str = "google-sheets",
) -> str:
    """Generate the computation of a binding a declarative form cannot express.

    Tier 1 (save_sheet_binding) covers reading rows, reading a row by key and
    setting named columns. It cannot express computation across rows -- grouping,
    aggregation, arithmetic. This generates just that part: a small Python
    function that turns the sheet's records into values, while the binding keeps
    declaring the document, the tab, the key column and the columns that may be
    written. Generated code produces values, never addresses, and cannot touch a
    column the binding does not list.

    Save the binding first (save_sheet_binding), including the column map a
    write is allowed to set; this fills in its computation.

    Three possible outcomes: clarifying questions (nothing is stored -- answer
    them and call again with answers_json), a successful compile (the code is
    stored switched OFF, and activate_sheet_binding_code turns it on after you
    have read it), or a failure after several attempts with the checker's own
    rejection.

    Requires admin permission: it stores code that this backend later executes.

    Args:
        name: Binding to generate the computation for.
        instruction: What to compute, in plain language. Omit to re-use the
            instruction already stored on the binding, which is what a plain
            recompile means.
        answers_json: JSON object of {"<question>": "<answer>"} answering a
            previous call's questions. Folded into the binding, so later
            recompiles reproduce rather than re-guess.
        force: Re-run the model even when nothing about the request changed.
        source_id: Data source holding the binding (default "google-sheets").
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    answers: dict[str, str] = {}
    if answers_json:
        try:
            parsed = json.loads(answers_json)
        except json.JSONDecodeError as exc:
            return f"Invalid answers_json: {exc}"
        if not isinstance(parsed, dict):
            return "answers_json must be a JSON object of question -> answer."
        answers = {str(k): str(v) for k, v in parsed.items()}

    from app.core.config import get_settings
    from app.application.sheet_compute_service import compile_compute

    executor = _binding_executor(deps)
    if executor is None:
        return "Data source executor not configured."
    return await _compute_call(
        compile_compute,
        source=source,
        name=name,
        instruction=instruction or None,
        answers=answers,
        settings=get_settings(),
        executor=executor,
        force=force,
        **_compute_deps(deps),
    )


@requires(Permission.READ)
async def get_sheet_binding_code(
    deps: ManagementDeps, name: str, source_id: str = "google-sheets"
) -> str:
    """Read the generated code of a binding, with its verification state.

    Use this before activating a binding, and whenever one behaves oddly: it
    reports the code itself, the model and instruction it came from, whether it
    is activated or stale, whether a person has edited it, and when its golden
    fixture last reproduced.

    Args:
        name: Binding to read the code of.
        source_id: Data source holding the binding (default "google-sheets").
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    binding = source.get_binding(name)
    if binding is None:
        return f"Binding '{name}' not found on '{source.id}'."
    if binding.compute is None:
        return (
            f"Binding '{name}' is a tier-1 binding: mapped declaratively, "
            "deterministic, no code. There is nothing to review."
        )
    from app.infrastructure.datasources.sheet_compute import TRANSFORM_SIGNATURE

    golden = binding.resolution.golden
    fixture = (
        f"{len(golden.input_rows)} row(s), output hash {golden.output_hash}"
        if golden else "none"
    )
    return "\n".join([
        _tier_line(binding),
        f"Signature: {TRANSFORM_SIGNATURE}",
        f"Golden fixture: {fixture}",
        f"Output shape: {binding.compute.output_shape}",
        "Code:",
        binding.compute.code,
    ])


@requires(Permission.WRITE)
async def edit_sheet_binding_code(
    deps: ManagementDeps,
    name: str,
    code: str,
    source_id: str = "google-sheets",
) -> str:
    """Replace a binding's generated code with a hand-written version.

    Held to exactly the checks the generated version was: the same allow-list on
    what the code may contain, the same sandbox, the same run-it-twice
    determinism check, and the same rule that a write may only produce values
    for the columns the binding lists. Being hand-written changes who is
    accountable, not what the code may do.

    This permanently stops regeneration for this binding: a later compile
    refuses rather than overwriting the edit. The binding is also switched off
    again, because this is new code and the previous approval was of the
    previous code.

    Requires admin permission: it stores code that this backend later executes.

    Args:
        name: Binding whose code to replace.
        code: The full replacement source, defining transform(records, params).
        source_id: Data source holding the binding (default "google-sheets").
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    from app.core.config import get_settings
    from app.application.sheet_compute_service import edit_compute_code

    return await _compute_call(
        edit_compute_code,
        source=source,
        name=name,
        code=code,
        settings=get_settings(),
        **_compute_deps(deps),
    )


@requires(Permission.WRITE)
async def activate_sheet_binding_code(
    deps: ManagementDeps, name: str, source_id: str = "google-sheets"
) -> str:
    """Switch a compiled transform on, after re-proving it against its fixture.

    Compiling and activating are two separate events on purpose: the first says
    the code passed its checks, the second says somebody read the code and its
    output and accepted it. Read get_sheet_binding_code first -- activating
    without doing so is exactly the step this design exists to make deliberate.

    Requires admin permission: it puts generated code into service.

    Args:
        name: Binding to activate.
        source_id: Data source holding the binding (default "google-sheets").
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    from app.core.config import get_settings
    from app.application.sheet_compute_service import activate_compute

    return await _compute_call(
        activate_compute,
        source=source,
        name=name,
        settings=get_settings(),
        **_compute_deps(deps),
    )


@requires(Permission.WRITE)
async def retest_sheet_binding_code(
    deps: ManagementDeps, name: str, source_id: str = "google-sheets"
) -> str:
    """Re-run a binding's frozen test and re-check the sheet's header row.

    Two independent questions: does the code still compute the answer it was
    approved for, and does the sheet still have the header row it was written
    against. Either one failing marks the binding stale and switches it off,
    which is a change to it -- hence a write, not a read.

    Args:
        name: Binding to re-test.
        source_id: Data source holding the binding (default "google-sheets").
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    from app.core.config import get_settings
    from app.application.sheet_compute_service import retest_compute

    executor = _binding_executor(deps)
    if executor is None:
        return "Data source executor not configured."
    return await _compute_call(
        retest_compute,
        source=source,
        name=name,
        settings=get_settings(),
        executor=executor,
        **_compute_deps(deps),
    )


@requires(Permission.WRITE)
async def mark_sheet_binding_stale(
    deps: ManagementDeps,
    name: str,
    reason: str = "",
    source_id: str = "google-sheets",
) -> str:
    """Switch a binding's generated code off until somebody re-confirms it.

    Use this the moment a generated binding looks wrong. It stops running
    immediately; re-testing it and activating it again are what bring it back.
    No admin permission is needed -- stopping something suspicious should never
    be the privileged direction.

    Args:
        name: Binding to mark stale.
        reason: Why, recorded on the binding and shown in the editor.
        source_id: Data source holding the binding (default "google-sheets").
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    from app.application.sheet_compute_service import mark_compute_stale

    return await _compute_call(
        mark_compute_stale,
        source=source,
        name=name,
        reason=reason,
        **_compute_deps(deps),
    )


@requires(Permission.READ)
async def probe_google_sheet(
    deps: ManagementDeps,
    file_id: str,
    sheet: str = "",
    header_row: int = 1,
    source_id: str = "google-sheets",
) -> str:
    """Read a spreadsheet's tabs, header row and a few real rows.

    The one call a binding is authored from: every column name a binding may
    use has to come from here, and the fingerprint it returns is what detects a
    later change to the header row.
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    executor = _binding_executor(deps)
    if executor is None:
        return "Data source executor not configured."
    from app.infrastructure.datasources.sheet_binding_runtime import probe_sheet
    try:
        result = await probe_sheet(source, executor, file_id, sheet or None, header_row)
    except Exception as exc:  # noqa: BLE001 — reported like the REST probe does
        return f"Could not probe that spreadsheet: {exc}"
    lines = [
        f"Spreadsheet: {file_id}",
        f"Tab: {result['sheet']} (sheet_id {result['sheet_id']})",
        "Tabs: " + ", ".join(f"{t['title']} ({t['sheet_id']})" for t in result["tabs"]),
        "Named ranges: " + (", ".join(n["name"] for n in result["named_ranges"]) or "(none)"),
        f"Header row: {result['header_row']}",
        "Headers: " + ", ".join(result["headers"]),
        f"Fingerprint: {result['fingerprint']}",
        "Sample rows:",
    ]
    for row in result["sample_rows"]:
        lines.append("  " + json.dumps(row, ensure_ascii=False))
    return "\n".join(lines)


def _binding_executor(deps: ManagementDeps) -> Any:
    """The container's executor, or a fresh one as a last resort.

    It has to be the container's: that one holds the data stream store, and a
    data source result is always written to a stream and handed on as a
    reference. An executor built here has no store, so its very first call
    raised "no data stream store is configured" — which is what broke
    probe_google_sheet, and with it the only way to author a binding.

    The fallback stays for a caller that assembles ManagementDeps itself (a
    test, a script): everything else a binding needs comes from the source
    definition it is handed, so a storeless executor is fine right up to the
    moment it has to stream something.
    """
    if deps.data_source_executor is not None:
        return deps.data_source_executor
    from app.infrastructure.datasources.executor import DataSourceExecutor
    return DataSourceExecutor()


@requires(Permission.READ)
async def list_sheet_bindings(deps: ManagementDeps, source_id: str = "google-sheets") -> str:
    """List the sheet bindings on a data source and what each one compiles to."""
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    if not source.bindings:
        return f"Data source '{source.id}' has no bindings."
    lines = [f"Bindings on '{source.id}' ({len(source.bindings)}):"]
    for binding in source.bindings:
        target = f"{binding.document.name or binding.document.file_id} / {binding.document.sheet}"
        detail = (
            f"mode {binding.read.mode}" if binding.operation == "read" and binding.read
            else f"mode {binding.write.mode}" if binding.write else "?"
        )
        lines.append(
            f"- **{binding.name}** ({binding.operation}, {detail}) on {target} "
            f"-> operation '{binding.name}'"
        )
        lines.append("  " + _tier_line(binding))
    return "\n".join(lines)


@requires(Permission.READ)
async def get_sheet_binding(
    deps: ManagementDeps, name: str, source_id: str = "google-sheets"
) -> str:
    """Read one binding back in full, as the JSON save_sheet_binding accepts."""
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    binding = source.get_binding(name)
    if binding is None:
        return f"Binding '{name}' not found on '{source.id}'."
    return _render_binding(binding)


@requires(Permission.WRITE)
async def save_sheet_binding(
    deps: ManagementDeps,
    binding_json: str,
    source_id: str = "google-sheets",
) -> str:
    """Create or replace a sheet binding, compiling it into an operation.

    Idempotent by name: a binding whose name already exists is replaced, so
    re-sending a corrected binding is the way to fix one.
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    try:
        payload = json.loads(binding_json)
    except json.JSONDecodeError as exc:
        return f"Invalid binding_json: {exc}"
    if not isinstance(payload, dict):
        return "binding_json must be a JSON object describing one binding."

    from app.domain.models.data_source_definition import validate_operations
    from app.domain.models.sheet_binding import (
        SheetBinding,
        header_fingerprint,
        validate_bindings,
    )
    from app.infrastructure.datasources.sheet_binding_compile import (
        refresh_binding_operations,
        stamp_compiled,
    )
    from app.infrastructure.datasources.sheet_binding_library import (
        ensure_binding_scripts,
    )

    try:
        binding = SheetBinding.model_validate(payload)
    except Exception as exc:
        return f"Invalid binding: {exc}"
    # Provenance and generated code are not caller-supplied; see the REST path
    # (`_parse_binding`) for the reasoning. Carried over from what is stored, so
    # editing the form of a tier-2 binding keeps its code, and never read from
    # the payload, so this tool cannot fabricate LLM provenance or smuggle in a
    # transform.
    stored = source.get_binding(binding.name)
    if stored is not None and stored.compute is not None:
        binding.compute = stored.compute.model_copy(deep=True)
        binding.resolution = stored.resolution.model_copy(deep=True)
    else:
        binding.compute = None
        binding.resolution.tier = "binding"
        binding.resolution.authored_by = "human"
        binding.resolution.instruction = None
        binding.resolution.model_id = None
        binding.resolution.answers = {}
        binding.resolution.golden = None
        binding.resolution.script_id = None
        binding.resolution.edited_by_human = False
    if not binding.sheet_schema.fingerprint:
        binding.sheet_schema.fingerprint = header_fingerprint(binding.sheet_schema.headers)

    replacing = source.get_binding(binding.name) is not None
    if not replacing and source.get_operation(binding.name) is not None:
        return (
            f"'{binding.name}' is already an operation of '{source.id}' — a "
            "binding compiles to an operation, so the names cannot collide."
        )
    bindings = [b for b in source.bindings if b.name != binding.name] + [binding]
    try:
        validate_bindings(bindings)
    except ValueError as exc:
        return f"Invalid binding: {exc}"
    updated = source.model_copy(update={
        "bindings": [stamp_compiled(b) for b in bindings],
        "operations": refresh_binding_operations(source, bindings),
    })
    try:
        validate_operations(updated)
    except ValueError as exc:
        return f"Invalid binding: {exc}"

    await deps.data_source_backend.update(source.id, updated)
    await ensure_binding_scripts(deps.script_backend)
    await _publish_datasources(deps)
    verb = "replaced" if replacing else "created"
    params = ", ".join(p.name for p in updated.get_operation(binding.name).params) or "none"
    return (
        f"Binding '{binding.name}' {verb} on '{source.id}' and compiled into "
        f"operation '{binding.name}' (params: {params}). "
        + (
            "It is a write, so calls go through the approval gate."
            if binding.operation == "write" else ""
        )
    ).strip()


@requires(Permission.DELETE)
async def delete_sheet_binding(
    deps: ManagementDeps, name: str, source_id: str = "google-sheets"
) -> str:
    """Delete a binding and the operation it compiled to."""
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    if source.get_binding(name) is None:
        return f"Binding '{name}' not found on '{source.id}'."
    from app.infrastructure.datasources.sheet_binding_compile import (
        refresh_binding_operations,
    )
    bindings = [b for b in source.bindings if b.name != name]
    updated = source.model_copy(update={
        "bindings": bindings,
        "operations": refresh_binding_operations(source, bindings),
    })
    await deps.data_source_backend.update(source.id, updated)
    await _publish_datasources(deps)
    return f"Binding '{name}' and its operation deleted from '{source.id}'."


@requires(Permission.READ)
async def preview_sheet_binding(
    deps: ManagementDeps,
    name: str,
    state_json: str = "",
    source_id: str = "google-sheets",
) -> str:
    """Resolve a binding against sample state and report what it would do.

    A write is planned, never sent: the sheet is read, the row resolved, the
    header fingerprint checked and the write composed, and what comes back is
    the target cells with their before and after values. A read is executed and
    its result summarised.
    """
    source, err = await _binding_source(deps, source_id)
    if err:
        return err
    binding = source.get_binding(name)
    if binding is None:
        return f"Binding '{name}' not found on '{source.id}'."
    state: dict = {}
    if state_json:
        try:
            state = json.loads(state_json)
        except json.JSONDecodeError as exc:
            return f"Invalid state_json: {exc}"
        if not isinstance(state, dict):
            return "state_json must be a JSON object."

    executor = _binding_executor(deps)
    from app.infrastructure.datasources.sheet_binding_runtime import (
        params_from_state,
        plan_write_binding,
        render_cell_changes,
        run_read_binding,
    )
    params = params_from_state(binding, state)
    try:
        if binding.operation == "read":
            result = await run_read_binding(source, executor, binding, params)
            count = len(result) if isinstance(result, list) else (0 if result is None else 1)
            return (
                f"Binding '{name}' would return {count} row(s):\n"
                + json.dumps(result, ensure_ascii=False, default=str)[:4000]
            )
        plan = await plan_write_binding(source, executor, binding, params)
        if plan["status"] == "skipped":
            return f"Binding '{name}' would write nothing: {plan['reason']}"
        lines = [
            f"Binding '{name}' would write to "
            f"{binding.document.name or binding.document.file_id} / "
            f"{binding.document.sheet}"
            + (f" row {plan['row_number']}" if plan.get("row_number") else " (new row)"),
            f"valueInputOption {plan['value_input_option']}, "
            f"blank_policy {plan['blank_policy']}",
        ]
        lines += ["  " + line for line in render_cell_changes(plan["cells"])]
        lines.append("Columns not listed above are not touched.")
        return "\n".join(lines)
    except Exception as exc:  # noqa: BLE001 — a preview reports, never raises
        return f"Binding '{name}' could not be previewed: {exc}"


@requires(Permission.WRITE)
async def create_pubsub_datasource(
    deps: ManagementDeps,
    source_id: str,
    name: str,
    topic: str,
    event_schema_json: str = "",
    subscription: str = "",
    project_id: str = "",
    description: str = "",
) -> str:
    """Deprecated spelling of ``create_event`` — Pub/Sub topics are events now."""
    return await create_event(
        deps, source_id, name, topic, event_schema_json, subscription, project_id, description,
    )


@requires(Permission.READ)
def list_pubsub_subscriptions(deps: ManagementDeps) -> str:
    """Report which workflow steps are currently subscribed, and to what."""
    if deps.pubsub_subscriber is None:
        return "Pub/Sub triggers are disabled (PUBSUB_ENABLED is false)."
    registrations = deps.pubsub_subscriber.registrations()
    if not registrations:
        return "No Pub/Sub trigger is currently subscribed."
    return "\n".join(
        f"- **{key}** → {subscription}" for key, subscription in sorted(registrations.items())
    )


@requires(Permission.ADMIN)
async def create_datasource(
    deps: ManagementDeps,
    source_id: str,
    name: str,
    base_url: str,
    operations_json: str,
    description: str = "",
    kind: str = "http",
    auth_json: str = "",
) -> str:
    if deps.data_source_backend is None:
        return "Data source creation unavailable: no persistent backend configured."
    try:
        operations = json.loads(operations_json)
    except json.JSONDecodeError as exc:
        return f"Invalid operations_json: {exc}"
    if not isinstance(operations, list):
        return "operations_json must be a JSON array."
    auth: dict = {"type": "none"}
    if auth_json:
        try:
            auth = json.loads(auth_json)
        except json.JSONDecodeError as exc:
            return f"Invalid auth_json: {exc}"

    # `google` auth may name only the configured principal — the MCP surface
    # must not be a way around the check the REST create path makes.
    subject_error = _google_subject_error(auth)
    if subject_error:
        return subject_error

    auth, from_config_error = _resolved_auth(auth, base_url)
    if from_config_error:
        return from_config_error

    existing = await deps.data_source_backend.get(source_id)
    if existing is not None:
        return f"Data source '{source_id}' already exists. Use update_datasource to modify it."

    from app.domain.models.data_source_definition import (
        DataSourceDefinition,
        validate_operations,
    )
    try:
        defn = DataSourceDefinition.model_validate({
            "id": source_id,
            "name": name,
            "description": description,
            "kind": kind,
            "base_url": base_url,
            "auth": auth,
            "operations": operations,
        })
        validate_operations(defn)
    except Exception as exc:
        return f"Invalid data source definition: {exc}"
    url_error = await _definition_url_error(defn)
    if url_error:
        return url_error

    await deps.data_source_backend.create(defn)
    await _publish_datasources(deps)
    return f"Data source '{source_id}' created with {len(defn.operations)} operation(s)."


@requires(Permission.ADMIN)
async def update_datasource(
    deps: ManagementDeps,
    source_id: str,
    name: str | None = None,
    description: str | None = None,
    base_url: str | None = None,
    operations_json: str | None = None,
    auth_json: str | None = None,
    pubsub_json: str | None = None,
) -> str:
    if deps.data_source_backend is None:
        return "Data source updates unavailable: no persistent backend configured."
    resolved, err = await _resolve_datasource_id(deps, source_id)
    if err:
        return err
    existing = await deps.data_source_backend.get(resolved)
    if existing is None:
        return f"Data source '{resolved}' not found."

    payload = existing.model_dump(mode="json")
    if name is not None:
        payload["name"] = name
    if description is not None:
        payload["description"] = description
    if base_url is not None:
        payload["base_url"] = base_url
    if operations_json is not None:
        try:
            operations = json.loads(operations_json)
        except json.JSONDecodeError as exc:
            return f"Invalid operations_json: {exc}"
        if not isinstance(operations, list):
            return "operations_json must be a JSON array."
        payload["operations"] = operations
    if auth_json is not None:
        try:
            payload["auth"] = json.loads(auth_json)
        except json.JSONDecodeError as exc:
            return f"Invalid auth_json: {exc}"
        subject_error = _google_subject_error(payload["auth"])
        if subject_error:
            return subject_error
        payload["auth"], from_config_error = _resolved_auth(payload["auth"], payload.get("base_url"))
        if from_config_error:
            return from_config_error
    if pubsub_json is not None:
        # {topic, subscription, project_id, event_schema} — kind == "pubsub".
        try:
            pubsub_block = json.loads(pubsub_json)
        except json.JSONDecodeError as exc:
            return f"Invalid pubsub_json: {exc}"
        if not isinstance(pubsub_block, dict):
            return "pubsub_json must be a JSON object."
        payload["pubsub"] = pubsub_block

    from app.domain.models.data_source_definition import (
        DataSourceDefinition,
        validate_operations,
    )
    try:
        defn = DataSourceDefinition.model_validate(payload)
        validate_operations(defn)
    except Exception as exc:
        return f"Invalid data source definition: {exc}"
    url_error = await _definition_url_error(defn)
    if url_error:
        return url_error

    await deps.data_source_backend.update(resolved, defn)
    await _publish_datasources(deps)
    return f"Data source '{resolved}' updated."


# --- Data source schema import ---
#
# Specifications are parsed by code, never re-typed by the model: the tools
# below hand back operation *names*, and the create/extend tools copy the
# parsed operation objects verbatim. That keeps a 500-endpoint OpenAPI
# document out of the context window and out of the failure modes of
# transcribing JSON.

def _parse_auth_block(auth_json: str, target_url: str | None = None):
    """(auth_model, None) or (None, error_str) from a JSON auth block.

    Resolves ``from_config`` first, so a schema behind a credential can be
    fetched by naming the backend's config key rather than pasting the secret.
    """
    if not auth_json:
        return None, None
    from pydantic import TypeAdapter

    from app.domain.models.data_source_definition import AnyDataSourceAuth
    try:
        raw = json.loads(auth_json)
    except json.JSONDecodeError as exc:
        return None, f"Invalid auth_json: {exc}"
    raw, from_config_error = _resolved_auth(raw, target_url)
    if from_config_error:
        return None, from_config_error
    try:
        return TypeAdapter(AnyDataSourceAuth).validate_python(raw), None
    except Exception as exc:
        return None, f"Invalid auth_json: {exc}"


async def _load_spec(schema_url: str, kind: str, auth_json: str):
    """(spec_dict, None) or (None, error_str)."""
    from app.infrastructure.datasources.discovery import (
        SpecFetchError,
        SpecParseError,
        fetch_and_parse_spec,
    )
    auth_model, err = _parse_auth_block(auth_json, schema_url)
    if err:
        return None, err
    try:
        spec = await fetch_and_parse_spec(
            schema_url,
            kind="graphql" if kind == "graphql" else "http",
            auth=auth_model,
        )
    except (SpecFetchError, SpecParseError) as exc:
        return None, f"Could not import the schema: {exc}"
    return spec, None


def _select_operations(spec: dict, names_csv: str):
    """(operations, None) or (None, error_str) — the named subset of a spec."""
    wanted = [n.strip() for n in names_csv.split(",") if n.strip()]
    available = {op["name"]: op for op in spec["operations"]}
    if not wanted:
        return None, (
            "operation_names is required — call import_datasource_schema first "
            "and pass a comma-separated subset of the names it lists."
        )
    missing = [n for n in wanted if n not in available]
    if missing:
        return None, (
            f"Unknown operation(s): {', '.join(missing)}. "
            f"Available: {', '.join(list(available)[:40])}"
            + (" …" if len(available) > 40 else "")
        )
    return [available[n] for n in wanted], None


@requires(Permission.WRITE)
async def import_datasource_schema(
    deps: ManagementDeps, schema_url: str, kind: str = "http", auth_json: str = ""
) -> str:
    spec, err = await _load_spec(schema_url, kind, auth_json)
    if err:
        return err
    lines = [
        f"Schema: {spec['source']} ({spec['kind']})",
        f"Declared base URL: {spec['base_url'] or '(none declared)'}",
        f"Operations: {len(spec['operations'])}",
    ]
    for op in spec["operations"]:
        target = op.get("path") or (op.get("query") or "")[:90]
        params = ", ".join(
            f"{p['name']}{'' if p['required'] else '?'}" for p in op.get("params") or []
        )
        summary = (op.get("summary") or "").strip()
        lines.append(
            f"- {op['name']} [{op['method']}] {target}"
            + (f" params: {params}" if params else "")
            + (f" — {summary}" if summary else "")
        )
    return "\n".join(lines)


@requires(Permission.ADMIN)
async def create_datasource_from_schema(
    deps: ManagementDeps,
    source_id: str,
    name: str,
    schema_url: str,
    operation_names: str,
    base_url: str = "",
    description: str = "",
    kind: str = "http",
    auth_json: str = "",
) -> str:
    if deps.data_source_backend is None:
        return "Data source creation unavailable: no persistent backend configured."
    existing = await deps.data_source_backend.get(source_id)
    if existing is not None:
        return (
            f"Data source '{source_id}' already exists. Use "
            "add_datasource_operations_from_schema to extend it."
        )
    spec, err = await _load_spec(schema_url, kind, auth_json)
    if err:
        return err
    operations, err = _select_operations(spec, operation_names)
    if err:
        return err

    resolved_base = base_url.strip() or spec["base_url"] or ""
    if not resolved_base:
        return (
            "No base URL: the specification declares none, so pass base_url "
            "explicitly."
        )
    auth: dict = {"type": "none"}
    if auth_json:
        try:
            auth = json.loads(auth_json)
        except json.JSONDecodeError as exc:
            return f"Invalid auth_json: {exc}"
    subject_error = _google_subject_error(auth)
    if subject_error:
        return subject_error
    auth, from_config_error = _resolved_auth(auth, resolved_base)
    if from_config_error:
        return from_config_error

    from app.domain.models.data_source_definition import (
        DataSourceDefinition,
        validate_operations,
    )
    try:
        defn = DataSourceDefinition.model_validate({
            "id": source_id,
            "name": name,
            "description": description,
            "kind": spec["kind"] if spec["kind"] == "graphql" else "http",
            "base_url": resolved_base,
            "auth": auth,
            "operations": operations,
        })
        validate_operations(defn)
    except Exception as exc:
        return f"Invalid data source definition: {exc}"
    url_error = await _definition_url_error(defn)
    if url_error:
        return url_error

    await deps.data_source_backend.create(defn)
    await _publish_datasources(deps)
    return (
        f"Data source '{source_id}' created from {spec['source']} with "
        f"{len(defn.operations)} operation(s): "
        f"{', '.join(op.name for op in defn.operations)}"
    )


@requires(Permission.ADMIN)
async def add_datasource_operations_from_schema(
    deps: ManagementDeps,
    source_id: str,
    schema_url: str,
    operation_names: str,
    kind: str = "http",
    auth_json: str = "",
) -> str:
    if deps.data_source_backend is None:
        return "Data source updates unavailable: no persistent backend configured."
    resolved, err = await _resolve_datasource_id(deps, source_id)
    if err:
        return err
    existing = await deps.data_source_backend.get(resolved)
    if existing is None:
        return f"Data source '{resolved}' not found."
    spec, err = await _load_spec(schema_url, kind, auth_json)
    if err:
        return err
    operations, err = _select_operations(spec, operation_names)
    if err:
        return err

    payload = existing.model_dump(mode="json")
    present = {op["name"] for op in payload["operations"]}
    added = [op for op in operations if op["name"] not in present]
    skipped = [op["name"] for op in operations if op["name"] in present]
    if not added:
        return f"Nothing to add — already present: {', '.join(skipped)}"
    payload["operations"] = [*payload["operations"], *added]

    from app.domain.models.data_source_definition import (
        DataSourceDefinition,
        validate_operations,
    )
    try:
        defn = DataSourceDefinition.model_validate(payload)
        validate_operations(defn)
    except Exception as exc:
        return f"Invalid data source definition: {exc}"
    url_error = await _definition_url_error(defn)
    if url_error:
        return url_error

    await deps.data_source_backend.update(resolved, defn)
    await _publish_datasources(deps)
    return (
        f"Added {len(added)} operation(s) to '{resolved}': "
        f"{', '.join(op['name'] for op in added)}"
        + (f" (skipped, already present: {', '.join(skipped)})" if skipped else "")
    )


@requires(Permission.DELETE)
async def delete_datasource(deps: ManagementDeps, source_id: str) -> str:
    if deps.data_source_backend is None:
        return "Data source deletion unavailable: no persistent backend configured."
    resolved, err = await _resolve_datasource_id(deps, source_id)
    if err:
        return err
    existing = await deps.data_source_backend.get(resolved)
    if existing is None:
        return f"Data source '{resolved}' not found."
    await deps.data_source_backend.delete(resolved)
    await _publish_datasources(deps)
    return f"Data source '{resolved}' deleted."


# ---------------------------------------------------------------------------
# Messaging tools
#
# The same provider abstraction the `slack` workflow step uses
# (app.infrastructure.messaging), so a message posted by an operator over MCP
# and one posted by a workflow step travel the identical code path.  The
# credential is never a parameter: providers read it from settings, which is why
# none of these take a token and none of them can be talked into using one.
# ---------------------------------------------------------------------------

_MESSAGING_PREVIEW_CHARS = 300


def _messaging(provider: str = ""):
    from app.infrastructure.messaging import get_provider

    return get_provider(provider or None)


def _render_messages(messages: list[Any]) -> str:
    if not messages:
        return "No messages."
    lines = []
    for message in messages:
        text = (message.text or "").replace("\n", " ⏎ ")
        if len(text) > _MESSAGING_PREVIEW_CHARS:
            text = text[:_MESSAGING_PREVIEW_CHARS] + "…"
        thread = f" [thread {message.thread_id}]" if message.thread_id else ""
        lines.append(f"- {message.id} {message.author or 'unknown'}{thread}: {text}")
    return "\n".join(lines)


@requires(Permission.WRITE)
async def post_message(
    deps: ManagementDeps,
    channel: str,
    text: str,
    thread_id: str = "",
    provider: str = "slack",
) -> str:
    try:
        posted = await _messaging(provider).post_message(
            channel, text, thread_id=thread_id or None
        )
    except Exception as exc:  # noqa: BLE001 — a tool reports, it does not raise
        return f"Could not post the message: {exc}"
    where = f" in thread {thread_id}" if thread_id else ""
    return f"Posted to {posted.channel}{where} as message {posted.id}."


@requires(Permission.READ)
async def read_messages(
    deps: ManagementDeps,
    channel: str,
    limit: int = 20,
    oldest: str = "",
    provider: str = "slack",
) -> str:
    try:
        messages = await _messaging(provider).read_history(
            channel, oldest=oldest or None, limit=limit
        )
    except Exception as exc:  # noqa: BLE001
        return f"Could not read the channel: {exc}"
    return _render_messages(messages)


@requires(Permission.READ)
async def read_thread(
    deps: ManagementDeps,
    channel: str,
    thread_id: str,
    provider: str = "slack",
) -> str:
    try:
        messages = await _messaging(provider).read_thread(channel, thread_id)
    except Exception as exc:  # noqa: BLE001
        return f"Could not read the thread: {exc}"
    return _render_messages(messages)


@requires(Permission.WRITE)
async def send_direct_message(
    deps: ManagementDeps,
    user_id: str,
    text: str,
    provider: str = "slack",
) -> str:
    try:
        messaging = _messaging(provider)
        channel = await messaging.open_dm(user_id)
        posted = await messaging.post_message(channel, text)
    except Exception as exc:  # noqa: BLE001
        return f"Could not send the direct message: {exc}"
    return f"Direct message sent to {user_id} (channel {channel}, message {posted.id})."


@requires(Permission.DELETE)
async def delete_message(
    deps: ManagementDeps,
    channel: str,
    message_id: str,
    provider: str = "slack",
) -> str:
    try:
        await _messaging(provider).delete_message(channel, message_id)
    except Exception as exc:  # noqa: BLE001
        return f"Could not delete the message: {exc}"
    return f"Message {message_id} deleted from {channel}."


# ---------------------------------------------------------------------------
# Teams, users and who may see a resource
#
# Thin layers over app.application.teams and the visibility-scoped backends:
# every rule (super admin vs team admin, "a team keeps an admin", "only the
# owner or a super admin changes who can see a resource", "only a super admin
# shares with a team other than their own") is enforced *there*, the same code
# the REST routes call, so this surface cannot grant more than the API does.
# What lives here is only turning "alice@example.com" / "Red" into ids, and
# saying what changed in words.
# ---------------------------------------------------------------------------

_NO_DIRECTORY = "Teams are not available: no user directory is configured."
_TEAM_ROLES = ("member", "admin")
_VISIBILITIES = ("public", "team", "private")
_CANDIDATES_SHOWN = 15


def _user_label(user: Any) -> str:
    """'Name <email> (id: sub)' for a UserRecord or a teams._user_dict."""
    get = user.get if isinstance(user, dict) else (lambda k: getattr(user, k, None))
    name, email, sub = get("name"), get("email"), get("sub")
    label = name or email or sub
    if email and email != label:
        label += f" <{email}>"
    return f"{label} (id: {sub})"


def _membership_text(team_id: str | None, role: str | None) -> str:
    from app.application.teams import team_name
    if not team_id:
        return "in no team"
    return f"{role or 'member'} of team '{team_name(team_id) or team_id}'"


def _candidates(items: list[Any], render) -> str:
    shown = ", ".join(render(i) for i in items[:_CANDIDATES_SHOWN])
    more = len(items) - _CANDIDATES_SHOWN
    return shown + (f" (and {more} more)" if more > 0 else "")


def _best_matches(items: list[Any], query: str, fields: tuple[str, ...]) -> list[Any]:
    """Exact (case-insensitive) match on any field first, else substring matches."""
    q = query.strip().lower()

    def values(item: Any) -> list[str]:
        get = item.get if isinstance(item, dict) else (lambda k: getattr(item, k, None))
        return [str(get(f)).lower() for f in fields if get(f)]

    exact = [i for i in items if q in values(i)]
    if exact:
        return exact
    return [i for i in items if any(q in v for v in values(i))]


async def _resolve_team(deps: ManagementDeps, query: str):
    """Returns ((team_id, team_name), None) or (None, error_str).

    An exact team id always resolves (it is what the REST routes take, and the
    authorization that follows is the routes' own). A name is looked up among
    the teams the caller may see — every team for a super admin, their own
    otherwise — so this never reveals another team's name.
    """
    from app.application import teams
    directory = deps.team_directory
    query = (query or "").strip()
    if not query:
        return None, "Say which team (its name or id)."
    team = await directory.get_team(query)
    if team is not None:
        return (team.id, team.name), None
    visible = await teams.list_teams(directory)
    matches = _best_matches(visible, query, ("name",))
    if len(matches) == 1:
        return (matches[0]["id"], matches[0]["name"]), None
    def render(t: dict) -> str:
        return f"{t['name']} (id: {t['id']})"

    if matches:
        return None, f"Ambiguous team '{query}' — matches: {_candidates(matches, render)}"
    available = _candidates(visible, render) if visible else "none"
    return None, f"Team '{query}' not found. Teams you can see: {available}"


async def _resolve_user(deps: ManagementDeps, query: str):
    """Returns (UserRecord, None) or (None, error_str).

    Accepts the user's id (token ``sub``), email or display name. An exact id
    always resolves, as the REST routes take one; an email or a name is looked
    up among the users the caller may list — everyone for a super admin, users
    in no team plus their own team for a team admin — so a team admin cannot
    use this to discover who is in another team.
    """
    from app.application import teams
    directory = deps.team_directory
    query = (query or "").strip()
    if not query:
        return None, "Say which user (their email, name or id)."
    user = await directory.get_user(query)
    if user is not None:
        return user, None
    visible = await teams.list_users(directory)
    matches = _best_matches(visible, query, ("email", "name", "sub"))
    if len(matches) == 1:
        return await directory.get_user(matches[0]["sub"]), None
    if matches:
        return None, (
            f"Ambiguous user '{query}' — matches: {_candidates(matches, _user_label)}. "
            "Use the email or id."
        )
    return None, (
        f"User '{query}' not found among the users you can manage. A user is "
        "known to carrier only after their first sign-in; list_users shows who is."
    )


@requires(Permission.READ)
async def who_am_i(deps: ManagementDeps) -> str:
    from app.application.teams import team_name
    from app.infrastructure.auth.authorization import get_current_subject
    subject = get_current_subject()
    if subject is None:
        return (
            "No caller identity is bound (authentication is off, or this is the "
            "platform itself): every team and visibility check passes."
        )
    if not subject.id:
        return (
            "Calling with the shared management API key: no user identity, not a "
            "super admin and in no team. Sees public resources only and cannot "
            "manage teams or users."
        )
    lines = [f"You are {_user_label({'sub': subject.id, 'name': subject.name, 'email': subject.email})}."]
    lines.append(
        "Super admin: yes — may manage every team, user and resource."
        if subject.is_super_admin else "Super admin: no."
    )
    if subject.team_id:
        lines.append(
            f"Team: {team_name(subject.team_id) or subject.team_id} (id: {subject.team_id}), "
            f"role: {subject.team_role or 'member'}."
        )
        if subject.team_role == "admin":
            lines.append(
                "As its team admin you may add users who are in no team to it as "
                "members, remove its members, and change who can see resources "
                "shared with it. Making or removing a team admin is a super admin's call."
            )
    else:
        lines.append("Team: none.")
    if not subject.is_super_admin and subject.team_role != "admin":
        lines.append("You may not manage teams or users.")
    return "\n".join(lines)


@requires(Permission.READ)
async def list_teams(deps: ManagementDeps) -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    listed = await teams.list_teams(deps.team_directory)
    if not listed:
        return "No teams visible to you."
    blocks = []
    for team in listed:
        members = team["members"]
        lines = [f"- **{team['name']}** (id: {team['id']}) — {len(members)} member(s)"]
        for m in members:
            lines.append(f"  - {_user_label(m)}: {m['role']}")
        blocks.append("\n".join(lines))
    return "\n".join(blocks)


@requires(Permission.READ)
async def list_users(deps: ManagementDeps, query: str = "") -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    users = await teams.list_users(deps.team_directory)
    if query.strip():
        users = _best_matches(users, query, ("email", "name", "sub"))
    if not users:
        return f"No users match '{query}'." if query.strip() else "No users found."
    lines = []
    for u in users:
        team = u["team"]
        where = f"{team['role']} of team '{team['name'] or team['id']}'" if team else "in no team"
        flag = ", super admin" if u["is_super_admin"] else ""
        lines.append(f"- {_user_label(u)}: {where}{flag}")
    return "\n".join(lines)


@requires(Permission.WRITE)
async def create_team(deps: ManagementDeps, name: str) -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    try:
        team = await teams.create_team(deps.team_directory, name)
    except teams.TeamConflict:
        clean = name.strip()
        existing = next(
            (t for t in await deps.team_directory.list_teams() if t.name == clean), None
        )
        if existing is None:  # pragma: no cover - raced with a delete
            raise
        return f"Team '{existing.name}' already exists (id: {existing.id}); nothing changed."
    return f"Team '{team['name']}' created (id: {team['id']})."


@requires(Permission.WRITE)
async def rename_team(deps: ManagementDeps, team: str, new_name: str) -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    resolved, err = await _resolve_team(deps, team)
    if err:
        return err
    team_id, old_name = resolved
    if old_name == (new_name or "").strip():
        teams.require_super_admin("rename teams")
        return f"Team '{old_name}' already has that name; nothing changed."
    renamed = await teams.rename_team(deps.team_directory, team_id, new_name)
    return f"Team '{old_name}' renamed to '{renamed['name']}' (id: {team_id})."


@requires(Permission.DELETE)
async def delete_team(deps: ManagementDeps, team: str) -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    resolved, err = await _resolve_team(deps, team)
    if err:
        return err
    team_id, name = resolved
    await teams.delete_team(
        deps.team_directory,
        team_id,
        [deps.agent_backend, deps.data_source_backend, deps.script_backend, deps.workflow_backend],
    )
    return f"Team '{name}' (id: {team_id}) deleted; its members are now in no team."


@requires(Permission.WRITE)
async def set_team_member(
    deps: ManagementDeps, user: str, team: str, role: str = "member"
) -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    role = (role or "member").strip().lower()
    if role not in _TEAM_ROLES:
        return f"Unknown role '{role}'; expected one of: {', '.join(_TEAM_ROLES)}."
    resolved, err = await _resolve_team(deps, team)
    if err:
        return err
    team_id, team_label = resolved
    # The same check teams.set_member opens with, made before looking the user
    # up so that a caller who may not manage this team is told exactly that.
    teams.require_team_manager(team_id)
    found, err = await _resolve_user(deps, user)
    if err:
        return err
    before = _membership_text(found.team_id, found.team_role)
    unchanged = found.team_id == team_id and (found.team_role or "member") == role
    await teams.set_member(deps.team_directory, team_id, found.sub, role)
    if unchanged:
        return f"{_user_label(found)} is already {role} of team '{team_label}'; nothing changed."
    return f"{_user_label(found)} is now {role} of team '{team_label}' (was: {before})."


@requires(Permission.DELETE)
async def remove_team_member(deps: ManagementDeps, user: str, team: str) -> str:
    from app.application import teams
    if deps.team_directory is None:
        return _NO_DIRECTORY
    resolved, err = await _resolve_team(deps, team)
    if err:
        return err
    team_id, team_label = resolved
    teams.require_team_manager(team_id)
    found, err = await _resolve_user(deps, user)
    if err:
        return err
    if found.team_id != team_id:
        return f"{_user_label(found)} is not a member of team '{team_label}'; nothing changed."
    await teams.remove_member(deps.team_directory, team_id, found.sub)
    return f"{_user_label(found)} removed from team '{team_label}'; they are now in no team."


async def _owned_resource(deps: ManagementDeps, kind: str, query: str):
    """(backend, resource, None) or (None, None, error) for a visibility change."""
    resolvers = {
        "workflow": (deps.workflow_backend, _resolve_workflow_id),
        "agent": (deps.agent_backend, _resolve_agent_id),
        "datasource": (deps.data_source_backend, _resolve_datasource_id),
        "script": (deps.script_backend, _resolve_script_id),
    }
    backend, resolve = resolvers[kind]
    if backend is None:
        return None, None, f"No {kind} backend is configured."
    resource_id, err = await resolve(deps, query)
    if err:
        return None, None, err
    resource = await backend.get(resource_id)
    if resource is None:
        return None, None, f"{kind.capitalize()} '{query}' not found."
    return backend, resource, None


@requires(Permission.WRITE)
async def set_resource_visibility(
    deps: ManagementDeps, kind: str, resource: str, visibility: str, team: str = ""
) -> str:
    from app.application.teams import team_name
    kind = (kind or "").strip().lower().replace(" ", "").replace("_", "")
    kind = {"datasources": "datasource", "workflows": "workflow", "agents": "agent",
            "scripts": "script"}.get(kind, kind)
    if kind not in ("workflow", "agent", "datasource", "script"):
        return (
            f"Unknown kind '{kind}'; expected workflow, agent, datasource or script "
            "(events have no owner or visibility of their own)."
        )
    visibility = (visibility or "").strip().lower()
    if visibility not in _VISIBILITIES:
        return f"Unknown visibility '{visibility}'; expected one of: {', '.join(_VISIBILITIES)}."
    if team.strip() and visibility != "team":
        return "A team can only be given with visibility 'team'."
    team_id = None
    if visibility == "team" and team.strip():
        if deps.team_directory is None:
            return _NO_DIRECTORY
        resolved, err = await _resolve_team(deps, team)
        if err:
            return err
        team_id = resolved[0]
    backend, existing, err = await _owned_resource(deps, kind, resource)
    if err:
        return err
    if kind == "workflow" and getattr(existing, "readonly", False):
        return f"Workflow '{existing.id}' is read-only and cannot be modified."
    before_vis = existing.visibility or "public"
    before_team = existing.team_id if before_vis == "team" else None
    # A copy: an in-process backend may hand out its stored object, and the
    # scoped backend compares the request against what is stored to decide
    # whether this is a visibility change only the owner may make.
    updated = existing.model_copy(deep=True)
    # Assigning marks the fields as explicitly requested, which is how the
    # scoped backend tells "share with this team" from "keep the stored one".
    updated.visibility = visibility
    if team_id is not None:
        updated.team_id = team_id
    saved = await backend.update(existing.id, updated)
    if kind == "workflow" and deps.refresh_runner is not None:
        await deps.refresh_runner(existing.id)
    if kind == "datasource":
        await _publish_datasources(deps)
    saved = saved if saved is not None else updated
    after_team = saved.team_id if saved.visibility == "team" else None

    def describe(vis: str, tid: str | None) -> str:
        return f"team (team '{team_name(tid) or tid}')" if vis == "team" else vis

    label = {"datasource": "Data source"}.get(kind, kind.capitalize())
    owner = getattr(saved, "owner_name", None) or getattr(saved, "owner_id", None) or "nobody"
    now = describe(saved.visibility, after_team)
    if (saved.visibility, after_team) == (before_vis, before_team):
        return f"{label} '{saved.id}' is already {now}; nothing changed. Owner: {owner}."
    return (
        f"{label} '{saved.id}' is now {now} (was: {describe(before_vis, before_team)}). "
        f"Owner: {owner}."
    )


# ─── Grants (data sources, agents, workflows) ────────────────────────────────

_GRANT_KIND_ALIASES = {
    "datasource": "datasource", "datasources": "datasource", "data source": "datasource",
    "data_source": "datasource", "agent": "agent", "agents": "agent",
    "workflow": "workflow", "workflows": "workflow",
}
_GRANT_ACCESS_LABEL = {"read": "read", "read_write": "read & write"}


def _grant_kind(kind: str) -> str | None:
    return _GRANT_KIND_ALIASES.get((kind or "").strip().lower())


def _grant_line(grant: dict[str, Any]) -> str:
    who = grant.get("grantee_name") or grant["grantee_id"]
    if grant.get("grantee_name") and grant["grantee_name"] != grant["grantee_id"]:
        who += f" (id: {grant['grantee_id']})"
    by = f", granted by {grant['granted_by_name']}" if grant.get("granted_by_name") else ""
    return (
        f"- {grant['grantee_type']} {who}: {_GRANT_ACCESS_LABEL.get(grant['access'], grant['access'])}"
        f"{by} [grant id: {grant['id']}]"
    )


async def _grant_target(deps: ManagementDeps, kind: str, resource: str):
    """(kind, resource_id, None) or (None, None, error)."""
    normalized = _grant_kind(kind)
    if normalized is None:
        return None, None, (
            f"Unknown kind '{kind}'; grants exist for datasource, agent and workflow."
        )
    _backend, found, err = await _owned_resource(deps, normalized, resource)
    if err:
        return None, None, err
    return normalized, found.id, None


async def _resolve_grantee(deps: ManagementDeps, grantee_type: str, query: str):
    """(grantee_id, None) or (None, error).

    A user by id, email or name among everyone the directory knows — the
    people a resource can be shared with are not limited to one's team. A
    workflow by id or name among those the caller can see, or by exact id
    for one they cannot (someone's private workflow they were told the id of).
    """
    query = (query or "").strip()
    if not query:
        return None, f"Say which {grantee_type} to grant access to."
    if grantee_type == "workflow":
        resolved, err = await _resolve_workflow_id(deps, query)
        return (resolved, None) if not err else (query, None)
    if deps.team_directory is None:
        return query, None
    user = await deps.team_directory.get_user(query)
    if user is not None:
        return user.sub, None
    users = await deps.team_directory.list_users()
    matches = _best_matches(users, query, ("email", "name", "sub"))
    if len(matches) == 1:
        return matches[0].sub, None
    if matches:
        return None, (
            f"Ambiguous user '{query}' — matches: {_candidates(matches, _user_label)}. "
            "Use the email or id."
        )
    return None, (
        f"User '{query}' not found. A user is known to carrier only after their "
        "first sign-in."
    )


def _grantee_type(grantee_type: str) -> str | None:
    value = (grantee_type or "user").strip().lower()
    return value if value in ("user", "workflow") else None


@requires(Permission.READ)
async def list_resource_grants(deps: ManagementDeps, kind: str, resource: str) -> str:
    from app.application import grants
    normalized, resource_id, err = await _grant_target(deps, kind, resource)
    if err:
        return err
    listed = await grants.list_grants(deps, normalized, resource_id)
    if not listed:
        return f"{normalized.capitalize()} '{resource_id}' is not shared beyond its visibility."
    return f"Grants on {normalized} '{resource_id}':\n" + "\n".join(_grant_line(g) for g in listed)


@requires(Permission.WRITE)
async def grant_resource_access(
    deps: ManagementDeps, kind: str, resource: str, grantee: str,
    grantee_type: str = "user", access: str = "read",
) -> str:
    from app.application import grants
    gtype = _grantee_type(grantee_type)
    if gtype is None:
        return f"Unknown grantee_type '{grantee_type}'; expected user or workflow."
    access = (access or "read").strip().lower().replace("-", "_").replace(" ", "_")
    access = {"rw": "read_write", "write": "read_write", "readwrite": "read_write",
              "read_only": "read", "readonly": "read"}.get(access, access)
    normalized, resource_id, err = await _grant_target(deps, kind, resource)
    if err:
        return err
    grantee_id, err = await _resolve_grantee(deps, gtype, grantee)
    if err:
        return err
    before = await grants.find_grant(deps, normalized, resource_id, gtype, grantee_id)
    saved = await grants.grant(
        deps, normalized, resource_id, grantee_type=gtype, grantee_id=grantee_id, access=access,
    )
    level = _GRANT_ACCESS_LABEL[saved["access"]]
    who = f"{gtype} {saved.get('grantee_name') or grantee_id}"
    if before is None:
        return f"Granted {who} {level} access to {normalized} '{resource_id}' [grant id: {saved['id']}]."
    if before["access"] == saved["access"]:
        return f"{who.capitalize()} already had {level} access to {normalized} '{resource_id}'; nothing changed."
    return (
        f"Changed {who}'s access to {normalized} '{resource_id}' from "
        f"{_GRANT_ACCESS_LABEL[before['access']]} to {level}."
    )


@requires(Permission.DELETE)
async def revoke_resource_access(
    deps: ManagementDeps, kind: str, resource: str, grantee: str, grantee_type: str = "user",
) -> str:
    from app.application import grants
    gtype = _grantee_type(grantee_type)
    if gtype is None:
        return f"Unknown grantee_type '{grantee_type}'; expected user or workflow."
    normalized, resource_id, err = await _grant_target(deps, kind, resource)
    if err:
        return err
    listed = await grants.list_grants(deps, normalized, resource_id)
    query = (grantee or "").strip()
    found = next((g for g in listed if g["id"] == query), None)
    if found is None:
        grantee_id, err = await _resolve_grantee(deps, gtype, query)
        if err:
            return err
        found = next(
            (g for g in listed if g["grantee_type"] == gtype and g["grantee_id"] == grantee_id),
            None,
        )
    if found is None:
        return (
            f"{gtype.capitalize()} '{query}' holds no grant on {normalized} '{resource_id}'; "
            "nothing changed."
        )
    await grants.revoke(deps, normalized, resource_id, found["id"])
    who = found.get("grantee_name") or found["grantee_id"]
    return f"Revoked {found['grantee_type']} {who}'s access to {normalized} '{resource_id}'."


# ---------------------------------------------------------------------------
# Runtime pools (app.application.runtime_pools)
# ---------------------------------------------------------------------------

def _pool_backend(deps: ManagementDeps) -> Any:
    return getattr(deps, "runtime_pool_backend", None)


async def _present_pool(deps: ManagementDeps, pool: Any) -> dict:
    from app.application.runners import get_runner_hub
    from app.application.runtime_pools import present
    from app.application.visibility import unwrap
    return await present(
        pool, agent_backend=deps.agent_backend, hub=get_runner_hub(),
        pool_backend=unwrap(_pool_backend(deps)), run_repository=deps.run_repository,
    )


@requires(Permission.READ)
async def list_runtime_pools(deps: ManagementDeps) -> str:
    """Every runtime pool the caller can see, with members and who is online."""
    import json as _json
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    pools = await backend.list()
    if not pools:
        return "No runtime pools."
    return _json.dumps([await _present_pool(deps, p) for p in pools], indent=2, default=str)


@requires(Permission.READ)
async def get_runtime_pool(deps: ManagementDeps, pool_id: str) -> str:
    import json as _json
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    pool = await backend.get(pool_id)
    if pool is None:
        return f"Runtime pool '{pool_id}' not found."
    if getattr(pool, "source", None) is not None:
        return f"Runtime pool '{pool_id}' is managed by repository '{pool.source.repo_name}': change it in git."
    return _json.dumps(await _present_pool(deps, pool), indent=2, default=str)


@requires(Permission.WRITE)
async def create_runtime_pool(
    deps: ManagementDeps, pool_id: str, name: str, description: str = "",
    visibility: str | None = None, team_id: str | None = None,
) -> str:
    from app.application.visibility import visibility_kwargs
    from app.domain.models.runtime_pool import RuntimePool
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    if visibility is not None and visibility not in ("private", "team", "public"):
        return "visibility must be private, team or public."
    if await backend.get(pool_id) is not None:
        return f"Runtime pool '{pool_id}' already exists."
    await backend.create(RuntimePool(
        id=pool_id, name=name, description=description or None, **visibility_kwargs(visibility, team_id),
    ))
    return f"Runtime pool '{pool_id}' created. Owners of runner agents add them with join_runtime_pool."


@requires(Permission.WRITE)
async def update_runtime_pool(
    deps: ManagementDeps, pool_id: str, name: str | None = None, description: str | None = None,
    visibility: str | None = None, team_id: str | None = None,
) -> str:
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    if visibility is not None and visibility not in ("private", "team", "public"):
        return "visibility must be private, team or public."
    pool = await backend.get(pool_id)
    if pool is None:
        return f"Runtime pool '{pool_id}' not found."
    if getattr(pool, "source", None) is not None:
        return f"Runtime pool '{pool_id}' is managed by repository '{pool.source.repo_name}': change it in git."
    updated = pool.model_copy()
    if name is not None:
        updated.name = name
    if description is not None:
        updated.description = description or None
    if visibility is not None:
        updated.visibility = visibility  # type: ignore[assignment]
    if team_id is not None:
        updated.team_id = team_id
    await backend.update(pool_id, updated)
    return f"Runtime pool '{pool_id}' updated."


@requires(Permission.DELETE)
async def delete_runtime_pool(deps: ManagementDeps, pool_id: str) -> str:
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    if await backend.get(pool_id) is None:
        return f"Runtime pool '{pool_id}' not found."
    users = [a.id for a in await unwrap_agents(deps) if a.default_runtime == "pool" and a.pool_id == pool_id]
    if users:
        return f"Runtime pool '{pool_id}' is used by agent(s) {', '.join(users)}; point them elsewhere first."
    await backend.delete(pool_id)
    return f"Runtime pool '{pool_id}' deleted."


async def unwrap_agents(deps: ManagementDeps) -> list:
    from app.application.visibility import unwrap
    return await unwrap(deps.agent_backend).list() if deps.agent_backend is not None else []


@requires(Permission.WRITE)
async def join_runtime_pool(deps: ManagementDeps, pool_id: str, agent_id: str) -> str:
    """Add the caller's own runner agent to a pool."""
    from app.application.runtime_pools import add_member
    from app.application.visibility import unwrap
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    pool = await backend.get(pool_id)
    if pool is None:
        return f"Runtime pool '{pool_id}' not found."
    if getattr(pool, "source", None) is not None:
        return f"Runtime pool '{pool_id}' is managed by repository '{pool.source.repo_name}': change it in git."
    resolved, err = await _resolve_agent_id(deps, agent_id)
    if err:
        return err
    agent = await deps.agent_backend.get(resolved)
    if agent is None:
        return f"Agent '{agent_id}' not found."
    await add_member(unwrap(backend), pool, agent)
    return (f"Agent '{agent.id}' joined runtime pool '{pool_id}': workflows using the pool may now run "
            f"on its machine. Leave with leave_runtime_pool.")


@requires(Permission.WRITE)
async def leave_runtime_pool(deps: ManagementDeps, pool_id: str, agent_id: str) -> str:
    """Take an agent out of a pool (its owner, the pool's editors, or its team's admins)."""
    from app.application.runtime_pools import remove_member
    from app.application.visibility import unwrap
    backend = _pool_backend(deps)
    if backend is None:
        return "Runtime pools are not available on this deployment."
    pool = await backend.get(pool_id)
    if pool is None:
        return f"Runtime pool '{pool_id}' not found."
    if getattr(pool, "source", None) is not None:
        return f"Runtime pool '{pool_id}' is managed by repository '{pool.source.repo_name}': change it in git."
    agent = await unwrap(deps.agent_backend).get(agent_id) if deps.agent_backend is not None else None
    await remove_member(unwrap(backend), pool, agent_id, agent)
    return f"Agent '{agent_id}' left runtime pool '{pool_id}'."


# ---------------------------------------------------------------------------
# Definition repositories (docs/definition-repos.md): super admins only. These
# tools never take or return a credential or webhook secret: they would land
# in a model transcript. Credentials are set in the UI or with the REST API.
# ---------------------------------------------------------------------------

_REPO_FIELDS = ("name", "url", "ref", "path", "mode", "visibility", "team_id", "trusted", "prune",
                "enabled", "poll_interval_s")


def _repo_service(deps: ManagementDeps) -> tuple[Any, str | None]:
    from app.infrastructure.auth.authorization import get_current_subject

    subject = get_current_subject()
    if subject is not None and not subject.is_super_admin:
        return None, "Refused: definition repositories need a super admin."
    svc = deps.definition_repo_service() if deps.definition_repo_service is not None else None
    if svc is None:
        return None, "Definition repositories are not enabled on this carrier."
    return svc, None


def _repo_json(svc: Any, repo: Any) -> str:
    return json.dumps(svc.present(repo), indent=2, default=str)


@requires(Permission.READ)
async def list_definition_repos(deps: ManagementDeps) -> str:
    svc, err = _repo_service(deps)
    if err:
        return err
    repos = await svc.list()
    if not repos:
        return "No definition repositories. Add one with create_definition_repo."
    return json.dumps([
        {k: v for k, v in svc.present(r).items() if k in ("id", "name", "url", "ref", "path", "mode", "visibility",
                                                         "team_id", "trusted", "enabled", "status")}
        for r in repos
    ], indent=2, default=str)


@requires(Permission.READ)
async def get_definition_repo(deps: ManagementDeps, repo_id: str) -> str:
    from app.application.definition_repos.service import RepoError

    svc, err = _repo_service(deps)
    if err:
        return err
    try:
        return _repo_json(svc, await svc.get(repo_id))
    except RepoError as exc:
        return str(exc)


@requires(Permission.WRITE)
async def create_definition_repo(
    deps: ManagementDeps, repo_id: str, url: str, name: str = "", ref: str = "main", path: str = "",
    mode: str = "read_only", visibility: str = "public", team_id: str = "", trusted: bool = False,
    prune: bool = True, enabled: bool = True, poll_interval_s: int = 300,
) -> str:
    from app.application.definition_repos.service import Author, RepoError, parse_input
    from app.infrastructure.auth.authorization import get_current_subject

    svc, err = _repo_service(deps)
    if err:
        return err
    subject = get_current_subject()
    author = Author(id=getattr(subject, "id", None), name=getattr(subject, "name", None) or "carrier user")
    try:
        body = parse_input({
            "id": repo_id, "url": url, "name": name, "ref": ref, "path": path, "mode": mode,
            "visibility": visibility, "team_id": team_id or None, "trusted": trusted, "prune": prune,
            "enabled": enabled, "poll_interval_s": poll_interval_s,
        })
        repo, secret = await svc.create(body, author)
    except RepoError as exc:
        return f"Refused: {exc}"
    status = await svc.sync(repo.id) if repo.enabled else repo.status
    hook = ("A webhook secret was generated; open the repository in Administration → Repositories "
            "and rotate it there to see it.") if secret else "Webhooks are unavailable (no KMS key or WEBHOOK_SECRET)."
    return (f"Definition repository '{repo.id}' added ({repo.mode}, {repo.visibility}, "
            f"{'trusted' if repo.trusted else 'untrusted'}). Sync: {status.state}"
            + (f" at {status.commit[:12]}" if status.commit else "")
            + (f" — {status.error}" if status.error else "")
            + f", counts {status.counts}, {len(status.problems)} problem(s). {hook} "
            "Private repositories need credentials, which are set in the UI only.")


@requires(Permission.WRITE)
async def update_definition_repo(
    deps: ManagementDeps, repo_id: str, name: str | None = None, url: str | None = None, ref: str | None = None,
    path: str | None = None, mode: str | None = None, visibility: str | None = None, team_id: str | None = None,
    trusted: bool | None = None, prune: bool | None = None, enabled: bool | None = None,
    poll_interval_s: int | None = None,
) -> str:
    from app.application.definition_repos.service import RepoError, parse_input

    svc, err = _repo_service(deps)
    if err:
        return err
    try:
        current = await svc.get(repo_id)
        given = {"name": name, "url": url, "ref": ref, "path": path, "mode": mode, "visibility": visibility,
                 "team_id": team_id, "trusted": trusted, "prune": prune, "enabled": enabled,
                 "poll_interval_s": poll_interval_s}
        data = {k: getattr(current, k) for k in _REPO_FIELDS}
        data.update({k: v for k, v in given.items() if v is not None})
        # Credentials stay as stored (the tool never carries one).
        data["auth"] = {"kind": current.auth.kind, "username": current.auth.username,
                        "known_hosts": current.auth.known_hosts}
        data["id"] = repo_id
        repo = await svc.update(repo_id, parse_input(data))
    except RepoError as exc:
        return f"Refused: {exc}"
    status = await svc.sync(repo.id) if repo.enabled else repo.status
    return f"Definition repository '{repo_id}' updated. Sync: {status.state}" + (f" — {status.error}" if status.error else "")


@requires(Permission.DELETE)
async def delete_definition_repo(deps: ManagementDeps, repo_id: str, keep_items: bool = False) -> str:
    from app.application.definition_repos.service import RepoError

    svc, err = _repo_service(deps)
    if err:
        return err
    try:
        changed = await svc.delete(repo_id, keep_items=keep_items)
    except RepoError as exc:
        return f"Refused: {exc}"
    return (f"Definition repository '{repo_id}' removed; {len(changed)} item(s) "
            f"{'detached (kept as ordinary items)' if keep_items else 'deleted, runners revoked'}.")


@requires(Permission.WRITE)
async def sync_definition_repo(deps: ManagementDeps, repo_id: str) -> str:
    from app.application.definition_repos.service import RepoError

    svc, err = _repo_service(deps)
    if err:
        return err
    try:
        status = await svc.sync(repo_id)
    except RepoError as exc:
        return str(exc)
    return json.dumps(status.model_dump(mode="json"), indent=2)
