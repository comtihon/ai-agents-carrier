"""Step executor for ``langgraph-agent`` and ``claude-agent`` step types.

Responsibilities
----------------
1. Load the ``AgentDefinition`` from the backend by ``agent_id``.
2. Determine the effective runtime (step ``runtime_override`` > agent ``default_runtime``).
3. Build the input dict from the workflow state using ``input_mapping``.
4. Spawn the agent through the runtime — ``local`` (pi-cloud-agent as a child
   process), ``docker`` (container) or ``k8s`` (Helm release) — send
   ``POST /start``, then suspend via LangGraph ``interrupt()`` until the agent
   calls back with its output.  All three speak the same HTTP protocol.

HTTP protocol
-------------
The backend spawns the agent (``runtime.spawn``) which starts a FastAPI server
on a known port.  The backend then calls::

    POST {agent_url}/start
    {
        "run_id":        "<run_id>",
        "input":         { ... },
        "callback_url":  "<backend_base_url>",
        "agent_config":  {
            "system_prompt":    "...",
            "model":            "...",
            "tools":            [{"name": ..., "command": ..., "env": {...}}],
            "blocked_commands": [...],
            "mcp_servers":      [...],
            "credentials":      {...},
            "extra":            {...}
        }
    }

The agent runs asynchronously and, when done, calls back to the backend::

    POST {callback_url}/api/v1/runs/{run_id}/agent/output
    { "output": { ... } }

That callback endpoint resumes the paused LangGraph run via
``Command(resume={"output": raw_output})``.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import os

import logging
from typing import TYPE_CHECKING, Any

import httpx

from app.steps.agent_outcome import AgentStepFailed


class AgentNeedsInput(RuntimeError):
    """The agent ended asking questions and the step asked for them back
    (``questions_mode: return``) instead of pausing the graph on an interrupt."""

    def __init__(self, questions: list[str]) -> None:
        super().__init__("; ".join(questions))
        self.questions = questions


class MetaLLMRejectionError(AgentStepFailed):
    """Raised when meta-LLM quality gate rejects a step's output.

    Carries the already-mapped workflow state so callers can surface the
    agent's actual output alongside the rejection reason instead of discarding it.
    """
    def __init__(self, message: str, mapped_result: dict[str, Any], reason: str) -> None:
        super().__init__(message, reason=reason, mapped_result=mapped_result)
from langgraph.types import interrupt

from app.core.config import get_settings

if TYPE_CHECKING:
    from app.core.config import Settings
    from app.domain.models.agent_definition import AgentDefinition
    from app.infrastructure.persistence.agent_backend import AgentDefinitionBackend
    from app.runtime.base import AgentRuntime

logger = logging.getLogger(__name__)

# --- Tools addon: bash-level tool grants ---
# Which tools exist is declared by the operator in the AGENT_TOOLS registry
# (see Settings.get_agent_tools); the agent's "tools" addon only toggles names
# from that registry. Nothing here knows any specific tool: a granted tool is
# sent as {name, command, env, cli_tools} with its env already resolved, and
# the env keys a tool claims are stripped from the generic credential sweep so
# they reach an agent only through that tool. Commands of registry tools the
# agent was NOT granted are sent as `blocked_commands` so the runtime can
# shadow them on PATH.

_COMPRESSION_INSTRUCTIONS: dict[str, str] = {
    "lite": (
        "Be concise. Drop filler words (just/really/basically/actually/simply). "
        "Fragments OK. Skip pleasantries and hedging."
    ),
    "full": (
        "Respond terse like a smart caveman. Drop: articles (a/an/the), filler words, "
        "pleasantries, hedging. Fragments OK. Use short synonyms (big not extensive, "
        "fix not 'implement a solution for'). Technical terms exact. Code blocks unchanged. "
        "Pattern: [thing] [action] [reason]. [next step]."
    ),
    "ultra": (
        "Maximum compression. Single words / symbols where possible. "
        "No articles, no filler, no fluff. Abbreviate freely. Code blocks exact and unchanged."
    ),
}

_PREVIOUS_TASK_GUIDANCE = (
    "You previously ran with this input and produced this output. Analyze the new "
    "input against your previous output (e.g. answers received vs questions you "
    "asked). If your previous open points are resolved, continue the original job "
    "from where you left off using the previous output plus the new information. "
    "If key questions remain unanswered or unclear, emit context_sufficient=false "
    "with the unanswered questions."
)


def _truncate_for_prompt(value: Any, cap: int = 4000) -> Any:
    """Walk ``value`` and truncate long string fields so they stay prompt-sized.

    Handles bare strings and top-level dict values (one level of nesting is
    enough for the ``input``/``final output`` blobs this is used for). Leaves
    non-str values (numbers, bools, nested dicts/lists) untouched.
    """
    def _cap(s: str) -> str:
        if len(s) <= cap:
            return s
        return s[:cap] + "…[truncated]"

    if isinstance(value, str):
        return _cap(value)
    if isinstance(value, dict):
        return {k: (_cap(v) if isinstance(v, str) else v) for k, v in value.items()}
    return value


async def _build_previous_task(
    repo: Any, run_id: str, step_id: str, visit_count: int
) -> dict[str, Any] | None:
    """Build the ``previous_task`` context block from the prior visit's task doc.

    NOTE: this looks up the prior visit using the plain (no clarification
    discriminator) key ``f"{run_id}_{step_id}_{visit_count - 1}"``. If the
    prior visit itself carried a clarification discriminator (i.e. it was
    re-run after answers), this plain-key lookup will miss and we return
    ``None`` — acceptable no-op for v1, documented here rather than solved.
    """
    if visit_count <= 0:
        return None
    prior = await repo.get_task(f"{run_id}_{step_id}_{visit_count - 1}")
    if not prior or prior.get("status") != "finished":
        return None
    final = None
    for o in reversed(prior.get("outputs", []) or []):
        if isinstance(o, dict) and o.get("type") == "final":
            final = o.get("content")
            break
    if final is None:
        return None
    return {
        "guidance": _PREVIOUS_TASK_GUIDANCE,
        "input": _truncate_for_prompt(prior.get("input")),
        "output": _truncate_for_prompt(final),
    }


async def _quota_resume_checkpoint(
    state: dict[str, Any], run_repository: Any, run_id: str, step_id: str, task_key: str,
    agent_task_repository: Any = None,
) -> dict[str, Any] | None:
    """The quota checkpoint this attempt of *step_id* goes on from, if any.

    A dynamic job's next attempt is a new child run: its job runner passes the
    previous attempt's checkpoint in ``state["_resume_checkpoint"]``. A
    workflow step parked on the quota queue runs again in the same run with
    the same task key: its own checkpoint is in run.state, used only while
    that task is still ``limited`` (a finished step's checkpoint can linger in
    a run.state written back from memory).
    """
    passed = state.get("_resume_checkpoint")
    if isinstance(passed, dict):
        return passed
    if run_repository is None:
        return None
    from app.steps.acp_executor import quota_checkpoint_key

    try:
        run = await run_repository.get(run_id)
    except Exception:  # noqa: BLE001 — without the run there is just nothing to resume
        logger.debug("run %s: could not read the quota checkpoint of step %s", run_id, step_id, exc_info=True)
        return None
    found = ((run.state or {}) if run is not None else {}).get(quota_checkpoint_key(step_id))
    if not isinstance(found, dict) or found.get("task_key") != task_key:
        return None
    if agent_task_repository is not None:
        try:
            task = await agent_task_repository.get_task(task_key)
        except Exception:  # noqa: BLE001 — unknown task state: do not resume blindly
            logger.debug("task %s: could not read its status", task_key, exc_info=True)
            return None
        if (task or {}).get("status") != "limited":
            return None
    return found


def _build_agent_config(
    agent_def: "AgentDefinition",
    settings: "Settings",
    step: dict[str, Any] | None = None,
    run_id: str | None = None,
    state: dict[str, Any] | None = None,
    datasource_grants: dict[str, list[str]] | None = None,
    workflow_id: str | None = None,
    workflow_brain_access: str | None = None,
    workflow_brain_write_prefixes: list[str] | None = None,
    brain_namespace: str | None = None,
    workflow_team_id: str | None = None,
    workspace_run_id: str | None = None,
) -> dict[str, Any]:
    """Build the ``agent_config`` payload to forward in ``POST /start``.

    *workspace_run_id*: the run whose id fills ``{workflow_id}`` in the ``s3``
    addon's path, when not *run_id* (an attempt resumed after a usage limit
    keeps the first attempt's archive). Grants always name *run_id*.

    The payload is built from ``agent_def.agent_input`` (which is passed
    through wholesale as ``extra`` and also promoted to top-level fields when
    recognised keys are present), plus ``mcp_servers`` and ``credentials``
    resolved from ``settings``.

    Security note: credential values are resolved strings (not env-var
    references) because the agent runs in a trusted container in the same
    cluster.  For production Kubernetes deployments, mounting K8s Secrets as
    env vars is a more secure alternative.

    Resolution rules
    ----------------
    - ``system_prompt``, ``model``: promoted from ``agent_input`` when present;
      otherwise ``None``.
    - ``mcp_servers``: built from ``settings.get_mcp_integrations()`` (the
      ``MCP_INTEGRATIONS`` registry), filtered to the servers the agent's
      ``mcp`` addon enables.  No addon → no servers.  Bearer tokens are
      resolved to values here, the same way tool env vars are.  The in-process
      ``datasources`` bridge is the one exception: it is never granted by the
      ``mcp`` addon, because that would be an all-or-nothing grant over every
      operation of every registered source.  It is granted per source and per
      operation by ``datasource`` addons instead, and carries a signed grant
      rather than the shared API key (see below).
    - ``datasources`` entry: present iff the agent has at least one
      ``datasource`` addon naming a source with at least one allowed operation.
      Its ``api_key`` is a signed capability grant listing the union of those
      operations — a capability, not a credential: the data source's own secret
      stays in this process and is resolved per request by the executor.  The
      grant is minted at spawn time, so editing the addon mid-run does not
      change what a running agent may do.
    - ``brain`` entry (shared company memory, gbrain): present iff gbrain is
      configured, a grant signing key resolves, and the effective access —
      ``min(agent.brain_access, workflow_brain_access)``, with a missing
      workflow level read as ``"none"`` — is ``read`` or ``write``.  Its
      ``api_key`` is a signed brain grant; a short section explaining the tools
      is appended to ``system_prompt``.
    - ``credentials``: API keys from every active LLM integration plus the
      generic credential sweep, minus every env var claimed by a tool in the
      ``AGENT_TOOLS`` registry.
    - ``tools``: one entry per registry tool the agent's ``tools`` addon
      enables, carrying its resolved ``env`` and optional ``command`` /
      ``cli_tools``. No addon → no tools. ``{"github_app": true}`` env vars
      are left out and listed under ``_github_app_env`` for
      ``materialize_github_app_env`` to mint and fill in.
    - ``blocked_commands``: commands of registry tools the agent did not get,
      for the runtime to shadow on PATH — minus any command it does legitimately
      run, either as a granted tool or as the launcher of a granted stdio MCP
      server, so one entry's denial never revokes another's grant.
    - ``extra``: the entire ``agent_input`` dict forwarded as-is.
    - ``description`` is NOT included.

    Note: step-level ``env_vars`` with ``from_config`` are NOT gated here —
    that path is an explicit operator override and deliberately bypasses the
    registry above.
    """
    from app.application.agent_github_env import PENDING_KEY as GITHUB_APP_PENDING_KEY
    from app.application.agent_github_env import pending_entry
    from app.core.config import BRAIN_MCP_NAME, DATASOURCES_MCP_NAME, McpIntegrationConfig

    agent_input: dict[str, Any] = agent_def.agent_input or {}

    # Promote known keys from agent_input.
    system_prompt = agent_input.get("system_prompt")
    model = agent_input.get("model")
    llm_provider_name = agent_input.get("llm_provider") or settings.llm_provider

    # Resolve provider → inject base_url + api_key_env into extra so the agent
    # can route to the right LLM without any hardcoded heuristics.
    extra: dict[str, Any] = dict(agent_input)
    if llm_provider_name:
        intg = settings.get_llm_integration(llm_provider_name)
        if intg:
            extra["llm_base_url"] = intg.base_url
            extra["llm_api_key_env"] = intg.resolved_api_key_env()

    # Inject S3 workspace config when the agent has an s3 addon attached.
    if agent_def.s3_addon is not None:
        from app.steps.acp_runner_workspace import workspace_path

        s3_addon = agent_def.s3_addon
        s3_path = workspace_path(s3_addon.path, workspace_run_id or run_id or "", state)
        extra["s3_bucket"] = s3_addon.bucket
        extra["s3_path"] = s3_path

    # Apply compression level: step config takes priority, then agent_input, then none.
    compression_level = (step or {}).get("compression_level") or agent_input.get("compression_level", "none")
    compression_instruction = _COMPRESSION_INSTRUCTIONS.get(compression_level or "none", "")
    if compression_instruction:
        system_prompt = (
            f"{compression_instruction}\n\n{system_prompt}"
            if system_prompt
            else compression_instruction
        )

    # Inject Output Protocol when the step declares an output_mapping.
    output_mapping = (step or {}).get("output_mapping") or {}
    _protocol_keys = list(output_mapping)
    if _protocol_keys:
        from app.steps.agent_outcome import required_output_keys

        # success_criteria.required (when set) names the fields that must be
        # there; the others are optional and must not be filled for form's sake.
        _required = [k for k in required_output_keys(step or {}) if k in output_mapping]
        _optional = [k for k in _protocol_keys if k not in _required]
        protocol = (
            "\n\n## Output Protocol\n\n"
            "Return your output as YAML or JSON (the orchestrator extracts either format)."
        )
        if _required:
            protocol += "\n\nIt MUST include these fields:\n\n" + "\n".join(f"- {k}" for k in _required)
        if _optional:
            protocol += (
                "\n\n" + ("Include these only when they apply" if _required else "Include those of these fields that apply")
                + "; leave the others out (never fill a field with a placeholder):\n\n"
                + "\n".join(f"- {k}" for k in _optional)
            )
        system_prompt = f"{system_prompt}{protocol}" if system_prompt else protocol.lstrip()
    if step is not None:
        # How the agent says it could not do the task: carrier decides the
        # step's outcome from it without an LLM (app.steps.agent_outcome).
        from app.steps.agent_outcome import result_protocol

        _result_protocol = result_protocol(structured=bool(_protocol_keys))
        system_prompt = f"{system_prompt}{_result_protocol}" if system_prompt else _result_protocol.lstrip()

    # --- MCP servers ---
    raw_integrations: list[McpIntegrationConfig] = settings.get_mcp_integrations()
    if agent_def.mcp_addon is None:
        enabled_mcp: set[str] | None = set()  # no addon → no MCPs
    else:
        enabled_mcp = agent_def.mcp_addon.enabled_servers()
    mcp_servers: list[dict[str, Any]] = []
    from app.application.agent_broker import broker_active, llm_broker_env, proxy_entry
    from app.domain.models.mcp_access import effective_access

    use_broker = broker_active(settings)
    broker_mcp: dict[str, list[str]] = {}
    broker_mcp_layers: dict[str, list[list[str]]] = {}
    broker_mcp_opts: dict[str, dict[str, Any]] = {}
    # Workflow-side narrowing (static step ``mcp_access``; a dynamic job's
    # step-level and pool-entry limits): can only restrict.
    use_limits = _use_mcp_limits(step, agent_def.id)
    for limits in use_limits:
        for server in limits:
            if server not in enabled_mcp:
                logger.info(
                    "agent '%s': mcp_access names server '%s' the agent does not have — no effect",
                    agent_def.id, server,
                )
    for intg in raw_integrations:
        if intg.name in (DATASOURCES_MCP_NAME, BRAIN_MCP_NAME):
            # Granted only by datasource addons / brain_access, below — never
            # by a checkbox.
            continue
        if intg.name not in enabled_mcp:
            continue
        # Agent addon level (absent for a plain ``true``), then the workflow's.
        addon_level = agent_def.mcp_addon.access_for(intg.name) if agent_def.mcp_addon else None
        access = effective_access(
            ([addon_level] if addon_level is not None else [])
            + [limits[intg.name] for limits in use_limits if intg.name in limits]
        )
        if not access.granted:
            logger.info("agent '%s': MCP server '%s' withheld (%s)", agent_def.id, intg.name, access.reason)
            continue
        narrows = bool(access.tool_layers) or access.permissions is not None
        if intg.brokered():
            if not use_broker:
                if intg.auth == "github_app" or intg.broker == "proxy":
                    logger.warning(
                        "agent '%s': MCP server '%s' is only reachable through the "
                        "credential broker (MCP_BROKER_ENABLED + a grant signing key) — skipped",
                        agent_def.id, intg.name,
                    )
                    continue
            else:
                # The agent gets carrier's proxy and a grant, never the credential.
                repos = (step or {}).get("github_repositories")
                has_repos = intg.auth == "github_app" and isinstance(repos, list) and bool(repos)
                # Read-only git clone credentials only for the step's listed
                # repositories: never installation-wide; and only if every
                # access layer allows them.
                git_read = intg.git_read_enabled() and has_repos and access.git_read
                mcp_servers.append(proxy_entry(intg, git_credentials=git_read))
                broker_mcp[intg.name] = list(intg.allowed_tools or ["*"])
                if access.tool_layers:
                    broker_mcp_layers[intg.name] = [list(t) for t in access.tool_layers]
                opts: dict[str, Any] = {}
                if has_repos:
                    opts["repositories"] = [str(r) for r in repos]
                if intg.auth == "github_app" and access.permissions is not None:
                    # The installation token is minted with exactly these:
                    # GitHub itself refuses anything beyond them.
                    opts["permissions"] = dict(access.permissions)
                if intg.git_read_enabled() and has_repos and not access.git_read:
                    opts["git_read"] = False
                if opts:
                    broker_mcp_opts[intg.name] = opts
                if git_read:
                    git_hint = _git_read_prompt([str(r) for r in repos])
                    system_prompt = f"{system_prompt}\n\n{git_hint}" if system_prompt else git_hint
                continue
        if narrows:
            # A direct server cannot be narrowed (carrier never sees its
            # calls): fail closed rather than hand over the full server.
            logger.warning(
                "agent '%s': MCP server '%s' has a narrowed access level but is not "
                "brokered, so it cannot be enforced — withheld",
                agent_def.id, intg.name,
            )
            continue
        entry: dict[str, Any] = {"name": intg.name, "transport": intg.transport, "env": intg.env}
        if intg.transport == "stdio":
            cmd = [intg.command] if intg.command else []
            cmd += intg.args
            entry["command"] = cmd
            # Tells the agent whether this server can be re-hosted over HTTP.
            entry["prestart_http"] = intg.prestart_http
        else:
            # An agent may need a different address than the backend uses — the
            # in-process bridge is loopback here but callback-reachable there.
            entry["url"] = intg.resolved_agent_url()
            api_key = intg.resolved_api_key()
            if api_key:
                entry["api_key"] = api_key
        mcp_servers.append(entry)

    if DATASOURCES_MCP_NAME in enabled_mcp:
        logger.warning(
            "agent '%s' still enables the '%s' MCP server in its mcp addon — that "
            "entry no longer grants anything. Data source access is granted per "
            "source and per operation by a datasource addon now; attach one with "
            "the operations this agent needs.",
            agent_def.id, DATASOURCES_MCP_NAME,
        )

    unknown_mcp = sorted(
        enabled_mcp - {intg.name for intg in raw_integrations} - {DATASOURCES_MCP_NAME}
    )
    if unknown_mcp:
        logger.warning(
            "agent '%s' enables MCP server(s) %s that are not declared in "
            "MCP_INTEGRATIONS (or are declared but unreachable) — ignored",
            agent_def.id, ", ".join(unknown_mcp),
        )

    # --- Datasource addons: one scoped grant over the in-process bridge ---
    # The union across addons, because an agent may need two sources and each
    # addon carries one.  Deduplicated per source, order preserved, so the
    # minted grant is stable for the same set of ticks.
    granted_operations: dict[str, list[str]] = {}
    for ds_addon in agent_def.datasource_addons:
        source_id = (ds_addon.source_id or "").strip()
        if not source_id:
            continue
        operations = granted_operations.setdefault(source_id, [])
        for operation in ds_addon.allowed_operations:
            name = (operation or "").strip()
            if name and name not in operations:
                operations.append(name)
    # A dynamic workflow's meta-agent may grant a job sources enabled for its
    # step on top of the agent's own addons (validated against the step's list
    # before they reach here).
    for source_id, operations_granted in (datasource_grants or {}).items():
        operations = granted_operations.setdefault(str(source_id).strip(), [])
        for operation in operations_granted or []:
            name = (operation or "").strip()
            if name and name not in operations:
                operations.append(name)
    # An addon that names a source but ticks no operation grants nothing, so it
    # must not even produce an entry — handing over a grant that authorizes
    # nothing would only make the agent's tool list mysteriously empty.
    granted_operations = {
        source_id: operations
        for source_id, operations in granted_operations.items()
        if operations
    }
    if granted_operations:
        from app.infrastructure.auth.datasource_grant import DatasourceGrant, mint_grant

        bridge = next(
            (i for i in raw_integrations if i.name == DATASOURCES_MCP_NAME), None
        )
        if bridge is None:
            logger.warning(
                "agent '%s' has datasource addon(s) but the '%s' bridge is "
                "disabled or unreachable (MCP_DATASOURCES_ENABLED) — no data "
                "source access granted",
                agent_def.id, DATASOURCES_MCP_NAME,
            )
        else:
            grant_token = mint_grant(
                DatasourceGrant(
                    run_id=run_id or "",
                    agent_id=agent_def.id,
                    grants=granted_operations,
                ),
                settings.resolved_datasource_grant_signing_key(),
                ttl_seconds=settings.datasource_grant_ttl_seconds,
            )
            if grant_token:
                mcp_servers.append({
                    "name": bridge.name,
                    "transport": bridge.transport,
                    "env": bridge.env,
                    "url": bridge.resolved_agent_url(),
                    "api_key": grant_token,
                })
                logger.info(
                    "agent '%s' (run '%s') granted %d data source operation(s) "
                    "across %d source(s)",
                    agent_def.id, run_id or "-",
                    sum(len(v) for v in granted_operations.values()),
                    len(granted_operations),
                )

    # --- Shared company memory (gbrain): one grant at the effective level ---
    brain_entry, brain_prompt = _brain_mcp_entry(
        agent_def, settings, run_id=run_id, workflow_id=workflow_id,
        workflow_brain_access=workflow_brain_access,
        workflow_brain_write_prefixes=workflow_brain_write_prefixes,
        brain_namespace=brain_namespace,
        workflow_team_id=workflow_team_id,
    )
    if brain_entry is not None:
        mcp_servers.append(brain_entry)
        system_prompt = f"{system_prompt}\n\n{brain_prompt}" if system_prompt else brain_prompt

    # --- Credentials (resolved API-key values) ---
    credentials: dict[str, str] = {}
    broker_llm: dict[str, list[str]] = {}
    for llm_intg in settings.get_llm_integrations():
        if llm_intg.uses_google_adc():
            # No key exists to forward: the access token is carrier's own
            # identity and expires within the hour, so an agent reaches this
            # provider only through the broker's LLM proxy.
            if use_broker:
                for env_name, env_value in llm_broker_env(llm_intg).items():
                    credentials.setdefault(env_name, env_value)
                broker_llm[llm_intg.name] = list(llm_intg.allowed_models or ["*"])
            continue
        key = llm_intg.resolved_api_key()
        if key and use_broker:
            # The agent's SDK talks to carrier's LLM proxy with the grant as key.
            for env_name, env_value in llm_broker_env(llm_intg).items():
                credentials.setdefault(env_name, env_value)
            broker_llm[llm_intg.name] = list(llm_intg.allowed_models or ["*"])
        elif key:
            credentials[llm_intg.resolved_api_key_env()] = key
    # Other backend credentials only when listed in AGENT_FORWARDED_CONFIG_KEYS.
    # This used to forward every *_API_KEY/_TOKEN/_SECRET env var to every
    # agent — HubSpot, lexoffice, the management MCP key — i.e. to whatever
    # machine the agent ran on (Nov 2026 incident hardening).
    forwardable_config = settings.get_forwardable_config()
    for key_name in settings.agent_forwarded_config_keys or []:
        val = forwardable_config.get(key_name)
        if val and key_name not in credentials:
            credentials[key_name] = val

    # --- Tools addon: grants from the AGENT_TOOLS registry ---
    # A tool the operator never declared grants nothing, and an addon that is
    # absent grants nothing at all. Every env var any registry tool claims is
    # removed from the generic sweep first, so a tool's secrets travel with
    # that tool or not at all — including to agents that have no tools addon.
    registry = settings.get_agent_tools()
    for claimed_key in settings.tool_env_keys():
        credentials.pop(claimed_key, None)

    tools_addon = agent_def.tools_addon
    enabled_tools: set[str] = tools_addon.enabled_tools() if tools_addon is not None else set()

    granted_tools: list[dict[str, Any]] = []
    # {"github_app": true} env vars, minted asynchronously after this returns
    # (app.application.agent_github_env.materialize_github_app_env).
    pending_github_app_env: list[dict[str, Any]] = []
    ungranted_commands: list[str] = []
    # Commands this agent legitimately runs, whether they arrived as a tool or as
    # the launcher of a granted stdio MCP server. Shadowing one of these because
    # some *other*, ungranted registry entry names the same binary would break
    # the grant that was made — an ungranted `uvx` tool must not stub out the
    # `uvx` a granted stdio MCP server needs to start.
    granted_commands: set[str] = {
        entry["command"][0] for entry in mcp_servers
        if entry.get("command")
    }
    for tool_name, spec in registry.items():
        if tool_name not in enabled_tools:
            if spec.command:
                ungranted_commands.append(spec.command)
            continue
        if spec.command:
            granted_commands.add(spec.command)
        for env_name, env_spec in spec.env.items():
            if env_spec.github_app:
                pending_github_app_env.append(
                    pending_entry(tool_name, env_name, env_spec.permissions)
                )
        granted_tools.append({
            "name": tool_name,
            "label": spec.label or tool_name,
            "description": spec.description,
            "command": spec.command,
            "env": settings.resolve_tool_env(spec),
            "bash_match": spec.bash_match,
            "cli_tools": {
                cli_name: cli.model_dump(mode="json")
                for cli_name, cli in spec.cli_tools.items()
            },
            "workspace_hook": spec.workspace_hook.model_dump(mode="json") if spec.workspace_hook else None,
        })

    blocked_commands = list(dict.fromkeys(
        c for c in ungranted_commands if c not in granted_commands
    ))

    unknown = sorted(enabled_tools - set(registry))
    if unknown:
        logger.warning(
            "agent '%s' enables tool(s) %s that are not declared in AGENT_TOOLS — ignored",
            agent_def.id, ", ".join(unknown),
        )

    # Resolve env_vars from step config
    env_vars: dict[str, str] = {}
    if step:
        # A workflow author picks these, so they are limited to the same
        # deliberately forwarded keys an agent gets anyway.
        allowed_keys = set(settings.agent_forwarded_config_keys or [])
        forwardable = {
            k: v for k, v in settings.get_forwardable_config().items() if k in allowed_keys
        }
        for entry in (step.get("env_vars") or []):
            name = entry.get("name", "").strip()
            if not name:
                continue
            if "from_config" in entry:
                val = forwardable.get(entry["from_config"])
                if val:
                    env_vars[name] = val
                elif entry["from_config"] not in allowed_keys:
                    logger.warning(
                        "agent '%s': env_vars %s from_config %s ignored — not in "
                        "AGENT_FORWARDED_CONFIG_KEYS",
                        agent_def.id, name, entry["from_config"],
                    )
            elif "value" in entry:
                env_vars[name] = str(entry["value"])

    # Forward meta-LLM settings to agent os.environ
    if hasattr(settings, 'meta_llm_provider') and settings.meta_llm_provider:
        env_vars["META_LLM_PROVIDER"] = settings.meta_llm_provider
    if hasattr(settings, 'meta_llm_model') and settings.meta_llm_model:
        env_vars["META_LLM_MODEL"] = settings.meta_llm_model

    result: dict[str, Any] = {
        "system_prompt": system_prompt,
        "model": model,
        "tools": granted_tools,
        "blocked_commands": blocked_commands,
        "mcp_servers": mcp_servers,
        "credentials": credentials,
        "extra": extra,
        "env_vars": env_vars,
        "expected_output_fields": list(_protocol_keys),
    }
    if pending_github_app_env:
        result[GITHUB_APP_PENDING_KEY] = pending_github_app_env
    if use_broker and (broker_mcp or broker_llm):
        from app.application.agent_broker import BROKER_KEY

        result[BROKER_KEY] = {"mcp": broker_mcp, "mcp_opts": broker_mcp_opts, "llm": broker_llm}
        if broker_mcp_layers:
            result[BROKER_KEY]["mcp_layers"] = broker_mcp_layers
    return result


def _use_mcp_limits(step: dict[str, Any] | None, agent_id: str) -> list[dict[str, Any]]:
    """The workflow's MCP access limits for this use, outermost first.

    ``mcp_access`` on a static agent step; a dynamic job carries its step's
    and its pool entry's as ``_mcp_access_layers``. Validated on save; a limit
    that no longer parses denies every server it names (fail closed).
    """
    from pydantic import ValidationError

    from app.domain.models.mcp_access import parse_mcp_access

    raw: list[Any] = []
    if step:
        if step.get("mcp_access"):
            raw.append(step["mcp_access"])
        raw.extend(m for m in (step.get("_mcp_access_layers") or []) if m)
    out: list[dict[str, Any]] = []
    for value in raw:
        try:
            out.append(parse_mcp_access(value))
        except ValidationError:
            logger.warning("agent '%s': invalid mcp_access on the step — the servers it names are withheld", agent_id)
            out.append({str(k): None for k in (value if isinstance(value, dict) else {})})
    return out


def _git_read_prompt(repositories: list[str]) -> str:
    """What an agent with read-only git credentials should know (no secret in it)."""
    repos = ", ".join(repositories)
    return (
        "## Git access\n\n"
        f"You may clone and fetch these GitHub repositories read-only over HTTPS: {repos} "
        "(for example `git clone --filter=blob:none https://github.com/<owner>/<name>.git`). "
        "Credentials come from git's credential helper; never put a token into a URL or a file. "
        "If cloning fails, read files with the GitHub MCP tools instead. "
        "Pushing is not possible with git: write branches, commits and pull requests "
        "with the GitHub MCP tools."
    )


async def _effective_brain_namespace(team_id: str | None = None) -> str | None:
    """The gbrain write namespace in effect for a workflow of *team_id* (its
    team's brain, else the global one; UI override, else deployment),
    ``""`` when shared memory is off, ``None`` without an integration."""
    from app.infrastructure.brain.integration import get_current

    integ = get_current()
    if integ is None:
        return None
    cfg = await (await integ.resolve(team_id)).safe_config()
    return cfg.write_namespace if cfg is not None else ""


def _brain_mcp_entry(
    agent_def: "AgentDefinition",
    settings: "Settings",
    *,
    run_id: str | None,
    workflow_id: str | None,
    workflow_brain_access: str | None,
    workflow_brain_write_prefixes: list[str] | None = None,
    brain_namespace: str | None = None,
    workflow_team_id: str | None = None,
) -> tuple[dict[str, Any] | None, str]:
    """The ``brain`` MCP entry and its prompt section, or ``(None, "")``.

    *brain_namespace*: the effective gbrain write namespace when the caller
    resolved the gbrain integration (``""``: shared memory is off); ``None``
    reads the deployment's settings (``GBRAIN_URL`` / ``GBRAIN_WRITE_NAMESPACE``).

    Fails closed at every step: no effective access, gbrain unconfigured, or
    no signing key each mean no entry (the first silently, the others with a
    warning, since somebody asked for access and is not getting it).
    """
    from app.core.config import BRAIN_MCP_NAME
    from app.domain.models.brain_access import effective_brain_access

    access = effective_brain_access(
        getattr(agent_def, "brain_access", "none"), workflow_brain_access
    )
    if access == "none":
        return None, ""
    configured = bool(brain_namespace) if brain_namespace is not None else settings.gbrain_configured()
    if not configured:
        logger.warning(
            "agent '%s' (run '%s') has shared memory access '%s' but gbrain is "
            "not configured (UI or GBRAIN_URL) — no shared memory tools offered",
            agent_def.id, run_id or "-", access,
        )
        return None, ""

    from app.core.config import normalize_brain_write_prefix, prefix_allowed
    from app.infrastructure.auth.brain_grant import BrainGrant, mint_brain_grant

    # Extra write prefixes: what the workflow asks for, bounded by the
    # operator allowlist. Read-only grants never carry any.
    write_prefixes: list[str] = []
    if access == "write" and workflow_brain_write_prefixes:
        allowed = set(settings.gbrain_write_prefixes_allowed or [])
        dropped: list[str] = []
        for requested in workflow_brain_write_prefixes:
            normalized = normalize_brain_write_prefix(requested)
            # A prefix inside an allowlisted one is allowed too: a step may
            # narrow to one work item's corner (gbrain maintenance items).
            if normalized is not None and prefix_allowed(normalized, allowed):
                if normalized not in write_prefixes:
                    write_prefixes.append(normalized)
            else:
                dropped.append(str(requested))
        if dropped:
            logger.warning(
                "agent '%s' (run '%s', workflow '%s'): brain write prefixes %s "
                "are not in GBRAIN_WRITE_PREFIXES_ALLOWED — dropped",
                agent_def.id, run_id or "-", workflow_id or "-", dropped,
            )

    token = mint_brain_grant(
        BrainGrant(
            run_id=run_id or "",
            agent_id=agent_def.id,
            workflow_id=workflow_id or "",
            team_id=workflow_team_id or "",
            access=access,
            write_prefixes=write_prefixes,
        ),
        settings.resolved_brain_grant_signing_key(),
        ttl_seconds=settings.brain_grant_ttl_seconds,
    )
    if not token:
        return None, ""
    logger.info(
        "agent '%s' (run '%s', workflow '%s') granted shared memory access '%s'"
        " (extra write prefixes: %s)",
        agent_def.id, run_id or "-", workflow_id or "-", access,
        ", ".join(write_prefixes) or "none",
    )
    namespace = (brain_namespace or settings.gbrain_write_namespace or "carrier").strip("/") or "carrier"
    lines = [
        "## Shared company memory",
        "",
        f"You have {access} access to the company's shared memory through the "
        f"`{BRAIN_MCP_NAME}` MCP tools. Check it before asking for or "
        "rediscovering context the company may already know:",
        "- `brain_search` for names, identifiers and exact phrases;",
        "- `brain_query` for concept or topic questions;",
        "- `brain_get_page` to read a page, `brain_list_pages` to browse;",
        "- `brain_recall` for short remembered facts about an entity.",
    ]
    if access == "write":
        lines += [
            "",
            "You may also record durable knowledge with `brain_put_page` "
            "(pass `expected_revision` from `brain_get_page` when updating an "
            f"existing page) and `brain_remember`. Writes are stored under the "
            f"`{namespace}/` namespace and attributed to this run. Write only "
            "reusable, verified knowledge. Never write secrets, credentials, "
            "tokens or customer personal data (PII).",
        ]
        if write_prefixes:
            prefix_list = ", ".join(f"`{p}`" for p in write_prefixes)
            lines += [
                "",
                f"This workflow also lets you write pages under {prefix_list}: "
                "a `brain_put_page` slug starting with one of these prefixes is "
                f"written at exactly the slug you give (not under `{namespace}/`). "
                "Any other slug still goes under the namespace.",
            ]
    return {
        "name": BRAIN_MCP_NAME,
        "transport": "streamable_http",
        "env": {},
        "url": settings.resolved_agent_mcp_brain_url(),
        "api_key": token,
    }, "\n".join(lines)


def _apply_usage_keys(
    target: dict[str, Any],
    step_id: str,
    raw_output: Any,
    judge_usage: dict[str, int] | None,
) -> None:
    """Write the three token-usage buckets into *target* (in place): the
    agent-LLM's own usage, the agent's post-compact meta-LLM usage (both keyed
    per step), and the backend judge (meta-LLM evaluator) usage (a single
    workflow-wide bucket). The buckets are never merged into one another; a
    key is omitted entirely when its source has no data — state-level
    ``_sum_usage`` reducers accumulate across workflow-loop re-executions.
    """
    if isinstance(raw_output, dict):
        agent_usage = raw_output.get("token_usage")
        if agent_usage:
            target[f"_agent_token_usage_{step_id}"] = agent_usage
        meta_usage = raw_output.get("meta_token_usage")
        if meta_usage:
            target[f"_meta_token_usage_{step_id}"] = meta_usage
    if judge_usage:
        target["_judge_token_usage"] = judge_usage


def _apply_mapping(
    source: dict[str, Any],
    mapping: dict[str, str] | None,
) -> dict[str, Any]:
    """Apply a key-mapping dict to *source*, returning a new dict.

    When *mapping* is ``None`` or empty the entire *source* is returned as-is.
    Otherwise only the keys listed in *mapping* are included, renamed according
    to the mapping::

        # mapping: {"workflow_key": "agent_key"}
        source = {"plan": "...", "request": "..."}
        mapping = {"plan": "task_description"}
        # result = {"task_description": "..."}
    """
    if not mapping:
        return dict(source)
    return {
        agent_key: source[workflow_key]
        for workflow_key, agent_key in mapping.items()
        if workflow_key in source
    }


async def _meta_llm_evaluate(
    raw_output: Any,
    input_data: Any,
    step_id: str,
    settings: "Settings",
    success_criteria: str | None = None,
    fail_criteria: str | None = None,
) -> dict:
    """Evaluate step output against optional criteria using a lightweight LLM.

    Returns: {"passed": bool, "reason": str, "usage": dict | None}
    ``usage``, when captured, has the shape
    ``{"input_tokens": int, "output_tokens": int, "total_tokens": int}`` — it is
    ``None`` when the underlying LLM client doesn't expose usage metadata or the
    call errored (no real call succeeded).
    Always returns passed=True on any failure (non-blocking).
    """
    try:
        from app.core.container import build_llm_native
        from langchain_core.messages import HumanMessage
        provider = settings.meta_llm_provider or settings.llm_provider
        model = settings.meta_llm_model
        llm = build_llm_native(provider, model, settings, max_tokens=512)

        request_text = (
            input_data.get("request")
            or input_data.get("task")
            or input_data.get("prompt")
            or str(input_data)
        ) if isinstance(input_data, dict) else str(input_data)
        output_text = (
            raw_output.get("result") or raw_output.get("answer") or str(raw_output)
            if isinstance(raw_output, dict) else str(raw_output)
        )

        has_criteria = bool(success_criteria or fail_criteria)
        if has_criteria:
            criteria_lines = []
            if success_criteria:
                criteria_lines.append(f"Success criteria: {success_criteria}")
            if fail_criteria:
                criteria_lines.append(f"Fail criteria: {fail_criteria}")
            criteria_text = "\n".join(criteria_lines)
            prompt = (
                "You are evaluating whether an AI agent step produced acceptable output.\n\n"
                f"Original request: {request_text}\n\n"
                f"Agent output:\n{output_text}\n\n"
                f"{criteria_text}\n\n"
                "Based on the criteria above, did the agent output PASS or FAIL?\n"
                "Respond with ONLY:\n"
                "DECISION: PASS or DECISION: FAIL\n"
                "REASON: <one line>"
            )
        else:
            prompt = (
                "You are evaluating whether an AI agent step produced useful output "
                "as part of a multi-step automated workflow.\n\n"
                f"Task context for this step: {request_text}\n\n"
                f"Agent output:\n{output_text}\n\n"
                "IMPORTANT: this agent is ONE step in a larger pipeline. "
                "It is NOT expected to complete the entire end-to-end task on its own. "
                "A researcher step should produce research/analysis. "
                "A planner step should produce a plan. "
                "A coder step should produce code changes. Etc.\n\n"
                "PASS if the output contains real, substantive content relevant to this step's role "
                "(e.g. a researcher step must have actual ticket data, repo URLs, file references — "
                "not placeholders like 'pending', 'unknown', 'cannot access').\n"
                "FAIL if the output is empty, an error/blocker message, fabricated placeholders, "
                "or lacks the actual data the step was supposed to gather.\n"
                "A researcher that says 'no Jira access' or 'pending ticket data' is a FAIL — "
                "it must have real ticket context and real repo info to pass.\n"
                "Do NOT fail because the agent did not implement the full end-to-end solution.\n"
                "Respond with ONLY:\n"
                "DECISION: PASS or DECISION: FAIL\n"
                "REASON: <one line>"
            )

        response = await llm.ainvoke([HumanMessage(content=prompt)])
        text = response.content if isinstance(response.content, str) else str(response.content)

        # Capture token usage off the AIMessage — modern LangChain chat models
        # (ChatAnthropic/ChatOpenAI/ChatGoogleGenerativeAI, all used by
        # build_llm_native) populate `usage_metadata` with
        # input_tokens/output_tokens/total_tokens. None when unavailable.
        usage: dict[str, int] | None = None
        _usage_meta = getattr(response, "usage_metadata", None)
        if _usage_meta:
            usage = {
                "input_tokens": _usage_meta.get("input_tokens", 0),
                "output_tokens": _usage_meta.get("output_tokens", 0),
                "total_tokens": _usage_meta.get("total_tokens", 0),
            }

        passed = True
        reason = ""
        for line in text.strip().splitlines():
            line = line.strip()
            if line.startswith("DECISION:"):
                raw_d = line[len("DECISION:"):].strip().upper()
                passed = (raw_d != "FAIL")
            elif line.startswith("REASON:"):
                reason = line[len("REASON:"):].strip()

        logger.info("[step '%s'] meta-LLM evaluation: %s — %s", step_id, "PASS" if passed else "FAIL", reason)
        return {"passed": passed, "reason": reason, "usage": usage}

    except Exception as exc:
        logger.warning("[step '%s'] meta-LLM evaluation failed: %s — defaulting to pass", step_id, exc)
        return {"passed": True, "reason": "evaluator error, defaulting to pass", "usage": None}


async def execute_agent_step(
    step: dict[str, Any],
    state: dict[str, Any],
    agent_backend: "AgentDefinitionBackend",
    run_id: str,
    callback_base_url: str,
    settings: "Settings | None" = None,
    run_repository: Any = None,
    pvc_lease_repository: Any = None,
    agent_task_repository: Any = None,
    warm_pod_repository: Any = None,
    use_meta_llm: bool = True,
    datasource_grants: dict[str, list[str]] | None = None,
    workflow_id: str | None = None,
    workflow_brain_access: str | None = None,
    workflow_brain_write_prefixes: list[str] | None = None,
    workflow_team_id: str | None = None,
    task_text: str | None = None,
) -> dict[str, Any]:
    """Execute a ``langgraph-agent`` or ``claude-agent`` step.

    Parameters
    ----------
    step:
        The raw step dict from the workflow YAML.  Required keys:

        - ``id``       — step identifier (for logging)
        - ``agent_id`` — references an ``AgentDefinition`` in the backend

        Optional keys:

        - ``runtime_override``  — overrides ``agent_def.default_runtime``
        - ``image_override``    — overrides ``agent_def.image`` (docker only)
        - ``input_mapping``     — ``{workflow_key: agent_key}`` dict
        - ``output_mapping``    — ``{agent_key: workflow_key}`` dict
        - ``output_key``        — single key to store the whole output dict
          (used when ``output_mapping`` is absent)
    state:
        Current workflow state dict.
    agent_backend:
        The ``AgentDefinitionBackend`` to look up the ``AgentDefinition``.
    run_id:
        The workflow run ID — passed to the agent and used for the callback URL.
    callback_base_url:
        Base URL of the backend (e.g. ``http://localhost:8000``).  The agent
        uses this to call back with its output.
    settings:
        App ``Settings`` instance.  Resolved lazily if not provided.
    datasource_grants:
        ``{source_id: [operation, ...]}`` granted on top of the agent's own
        ``datasource`` addons. Only the dynamic-workflow job runner passes it,
        after checking the sources against those enabled for its step; a
        workflow's YAML cannot set it.
    workflow_id / workflow_brain_access:
        The running workflow and its ``brain_access`` level. The agent's shared
        memory access is the lower of this and the agent's own level; ``None``
        counts as ``"none"`` (fail closed).
    workflow_brain_write_prefixes:
        The workflow's ``brain_write_prefixes``: extra gbrain slug prefixes its
        agents may write under. Only those in ``GBRAIN_WRITE_PREFIXES_ALLOWED``
        reach a ``write`` grant.
    workflow_team_id:
        The workflow's team. Its agents use that team's gbrain when it has one
        (UI override or ``GBRAIN_TEAMS``), else the global one; the grant
        carries it so ``/mcp/brain`` calls the same brain.
    task_text:
        The step's ``user_template`` rendered against state. When given it is
        the agent's task (``request``) instead of the run's request, and only
        the keys ``input_mapping`` names travel with it.

    Returns
    -------
    dict
        A partial state update dict to be merged into the workflow state.

    Raises
    ------
    ValueError
        When the agent definition is not found, the runtime type is unknown,
        or the agent output cannot be parsed.
    """
    step_id: str = step["id"]
    agent_id: str = step["agent_id"]

    _visit_count = int((state.get("_visit_counts") or {}).get(step_id, 0))
    task_key = f"{run_id}_{step_id}_{_visit_count}"
    if state.get("_clarification_answers"):
        _ans_hash = hashlib.sha1(json.dumps(state["_clarification_answers"], sort_keys=True, default=str).encode()).hexdigest()[:8]
        task_key += f"_c{_ans_hash}"

    # --- 1. Load agent definition ---
    agent_def: AgentDefinition | None = await agent_backend.get(agent_id)
    if agent_def is None:
        raise ValueError(
            f"[step '{step_id}'] AgentDefinition '{agent_id}' not found. "
            "Register the agent via POST /api/v1/agents before using it in a workflow."
        )

    # --- 2. Determine effective runtime ---
    # This use of the agent may run it elsewhere and with other addons
    # (app.domain.models.agent_usage): ``runtime`` / ``addons`` on the step.
    from app.domain.models.agent_usage import apply_session_options, apply_usage
    agent_def = apply_usage(agent_def, step.get("runtime"), step.get("addons"), step.get("runtime_override"))
    # model / reasoning_effort / acp_config_options on the step (rendered by the
    # graph) override the agent's ACP session options for this use only.
    agent_def = apply_session_options(agent_def, step)
    runtime_type: str = agent_def.default_runtime
    logger.info(
        "[step '%s'] agent='%s' runtime='%s' run_id='%s'",
        step_id, agent_id, runtime_type, run_id,
    )

    # --- 3. Resolve settings ---
    if settings is None:
        settings = get_settings()

    # --- 4. Build input from state via input_mapping ---
    input_mapping: dict[str, str] | None = step.get("input_mapping")
    input_data: dict[str, Any] = _apply_mapping(state, input_mapping)
    if task_text is not None:
        # The step's rendered user_template IS the task: it replaces the run's
        # request, and the rest of state only travels when input_mapping names it.
        input_data = {**(input_data if input_mapping else {}), "request": task_text}
    # If a previous ask_context interrupt was answered, fold those answers into
    # the input so the agent can use them as clarifying context.
    if state.get("_clarification_answers"):
        input_data = {**input_data, "clarification_context": state["_clarification_answers"]}
    if _visit_count > 0 and agent_task_repository is not None:
        _prev_task = await _build_previous_task(agent_task_repository, run_id, step_id, _visit_count)
        if _prev_task:
            input_data = {**input_data, "previous_task": _prev_task}

    # --- 5. Spawn the agent and drive it over HTTP ---
    # All three runtimes speak the same protocol: spawn, POST /start, then
    # suspend on an interrupt until the agent calls back with its output.
    from app.runtime.factory import get_runtime

    # A runner agent runs on a machine that dialled carrier: nothing to spawn.
    # A pool agent runs on a member of its runtime pool, which is a runner.
    if agent_def.default_runtime in ("runner", "pool"):
        # A runner has no runtime to spawn into (``runtime`` stays None below),
        # so only an ACP agent, driven over the runner's control socket, can run there.
        if agent_def.protocol != "acp":
            raise ValueError(f"[step '{step_id}'] agent '{agent_id}' runs on a runner and must use protocol 'acp'")
        runtime_type = "runner"
    elif runtime_type in ("runner", "pool"):
        raise ValueError(f"[step '{step_id}'] agent '{agent_id}' is not a runner agent (set it up from a connected machine)")
    runtime: AgentRuntime | None = None if runtime_type == "runner" else get_runtime(
        runtime_type,
        registry_username=settings.docker_registry_username,
        registry_password=settings.docker_registry_password,
        agent_namespace=settings.agent_namespace,
        callback_override_url=settings.agent_callback_url,
        agent_service_account=settings.agent_service_account,
        local_agent_dir=settings.local_agent_dir,
        local_agent_command=settings.local_agent_command,
    )
    # An earlier attempt of this step that stopped on its account's usage limit:
    # go on where it stopped (acp_executor), in the same workspace archive.
    resume_checkpoint = (
        await _quota_resume_checkpoint(state, run_repository, run_id, step_id, task_key, agent_task_repository)
        if agent_def.protocol == "acp" and agent_def.default_runtime != "pool" else None
    )
    if resume_checkpoint is not None and resume_checkpoint.get("agent_id") not in (None, agent_def.id):
        resume_checkpoint = None  # another agent's: nothing of it applies
    agent_config_payload = _build_agent_config(
        agent_def, settings, step=step, run_id=run_id, state=state, datasource_grants=datasource_grants,
        workspace_run_id=(resume_checkpoint or {}).get("workspace_run_id"),
        workflow_id=workflow_id, workflow_brain_access=workflow_brain_access,
        workflow_brain_write_prefixes=workflow_brain_write_prefixes,
        brain_namespace=await _effective_brain_namespace(workflow_team_id),
        workflow_team_id=workflow_team_id,
    )
    from app.application.agent_github_env import materialize_github_app_env

    agent_config_payload = await materialize_github_app_env(
        agent_config_payload, settings=settings, step=step, agent_id=agent_def.id,
    )
    resolved_env_vars: dict[str, str] = agent_config_payload.get("env_vars") or {}
    if agent_def.protocol != "acp":
        # ACP agents get their grant in acp_executor, once the runner (if any)
        # is known; everything else is bound to the pod/container spawned here.
        from app.application.agent_broker import (
            attach_callback_grant,
            bind_agent_grants,
            materialize_grant,
            pod_binding,
        )

        _cnf = None
        if runtime_type == "k8s" and hasattr(runtime, "_release_name"):
            _cnf = pod_binding(settings, getattr(runtime, "_namespace", settings.agent_namespace),
                               runtime._release_name(agent_def, run_id))
        agent_config_payload = await materialize_grant(
            agent_config_payload, settings=settings, agent_id=agent_def.id, run_id=run_id,
            scope=task_key, workflow_id=workflow_id,
            base_url=getattr(settings, "agent_callback_url", None) or callback_base_url or settings.base_url,
            cnf=_cnf,
        )
        agent_config_payload = bind_agent_grants(agent_config_payload, settings=settings, cnf=_cnf)
        agent_config_payload = attach_callback_grant(
            agent_config_payload, settings=settings, run_id=run_id, step_id=step_id,
            scope=task_key, agent_id=agent_def.id, cnf=_cnf,
        )

    # ACP agents (behind acp-web-proxy) are driven over a WebSocket instead of
    # /start + /poll; everything after the raw output is shared.
    if agent_def.protocol == "acp":
        from app.steps.acp_executor import run_acp_agent
        from app.steps.acp_pool_executor import run_pool_agent
        run_acp = run_pool_agent if agent_def.default_runtime == "pool" else run_acp_agent
        _resume_kw = {"resume_checkpoint": resume_checkpoint} if resume_checkpoint is not None else {}
        raw_output = await run_acp(
            **_resume_kw,
            step=step,
            agent_def=agent_def,
            input_data=input_data,
            agent_config=agent_config_payload,
            runtime=runtime,
            run_id=run_id,
            task_key=task_key,
            callback_base_url=callback_base_url,
            settings=settings,
            run_repository=run_repository,
            agent_task_repository=agent_task_repository,
            agent_backend=agent_backend,
            workflow_id=workflow_id,
        )
        await _revoke_step_grant(settings, task_key)
        return await _finalize_agent_output(
            step, raw_output, input_data, settings,
            run_id=run_id, run_repository=run_repository, use_meta_llm=use_meta_llm,
        )

    # --- HTTP poll protocol: spawn, /start, poll until finished ---
    async def _drive_http_poll() -> dict:
        # --- Warm pod reuse: check if a warm pod is available for this agent ---
        _is_warm_reuse = False
        _warm_agent_url: str | None = None
        if warm_pod_repository is not None and runtime_type == "k8s":
            _warm_record = await warm_pod_repository.get(run_id, agent_id)
            if _warm_record is not None:
                try:
                    async with httpx.AsyncClient() as _hc:
                        _hr = await _hc.get(f"{_warm_record.agent_url}/health", timeout=5.0)
                        if _hr.status_code == 200:
                            _is_warm_reuse = True
                            _warm_agent_url = _warm_record.agent_url
                        else:
                            # Unhealthy pod — delete stale record, fall through to spawn
                            try:
                                await warm_pod_repository.delete(run_id, agent_id)
                            except Exception:
                                pass
                except Exception:
                    # Pod gone — delete the stale record for this specific agent
                    try:
                        await warm_pod_repository.delete(run_id, agent_id)
                    except Exception:
                        pass

        # LangGraph reruns the node from scratch on resume. Detect this by checking
        # whether a container already exists for this run (spawned in the first execution).
        # If so, skip spawn+start — interrupt() will return immediately with the stored output.
        _is_resume = (
            not _is_warm_reuse
            and hasattr(runtime, "has_container_for_run")
            and await runtime.has_container_for_run(agent_def, run_id)
        )

        container_callback_url = callback_base_url  # default; overridden below for docker/non-resume
        if _is_warm_reuse:
            # Warm pod still alive — reuse it: send a fresh /start and enter poll loop.
            agent_url = _warm_agent_url  # type: ignore[assignment]
            container_callback_url = runtime.rewrite_callback_url(callback_base_url)
            logger.info("[step '%s'] reusing warm pod at %s for run '%s'", step_id, agent_url, run_id)
            try:
                async with httpx.AsyncClient() as client:
                    resp = await client.post(
                        f"{agent_url}/start",
                        json={
                            "run_id": run_id,
                            "task_id": task_key,
                            "input": input_data,
                            "callback_url": container_callback_url,
                            "agent_config": agent_config_payload,
                        },
                        timeout=10.0,
                    )
                    resp.raise_for_status()
            except Exception as exc:
                raise RuntimeError(
                    f"[step '{step_id}'] Failed to start warm agent at {agent_url}: {exc}"
                ) from exc
            if agent_task_repository is not None:
                from datetime import datetime, timezone
                _task_doc = {
                    "_id": task_key,
                    "run_id": run_id,
                    "step_id": step_id,
                    "agent_id": agent_id,
                    "agent_url": agent_url,
                    "input": input_data,
                    "agent_config": agent_config_payload if isinstance(agent_config_payload, dict) else {},
                    "status": "pending",
                    "loop_count": 0,
                    "max_loops": get_settings().agent_max_loops,
                    "outputs": [],
                    "created_at": datetime.now(timezone.utc),
                    "updated_at": datetime.now(timezone.utc),
                }
                try:
                    await agent_task_repository.save_task(_task_doc)
                except Exception as _e:
                    logger.warning("[step '%s'] failed to save agent task (warm reuse): %s", step_id, _e)
        elif not _is_resume:
            # --- 5a. Spawn the agent HTTP server ---
            agent_url = await runtime.spawn(agent_def, step, run_id, callback_base_url, extra_env=resolved_env_vars)
            logger.info("[step '%s'] agent server spawned at %s", step_id, agent_url)

            # For Docker, the agent runs in a container where localhost = itself.
            container_callback_url = runtime.rewrite_callback_url(callback_base_url)

            # --- 5b. Send POST /start to the agent ---
            try:
                async with httpx.AsyncClient() as client:
                    resp = await client.post(
                        f"{agent_url}/start",
                        json={
                            "run_id": run_id,
                            "task_id": task_key,
                            "input": input_data,
                            "callback_url": container_callback_url,
                            "agent_config": agent_config_payload,
                        },
                        timeout=10.0,
                    )
                    resp.raise_for_status()
            except Exception as exc:
                try:
                    await runtime.terminate(agent_url)
                except Exception:
                    pass
                raise RuntimeError(
                    f"[step '{step_id}'] Failed to start agent at {agent_url}: {exc}"
                ) from exc

            logger.info(
                "[step '%s'] agent started — polling run '%s' until output arrives",
                step_id, run_id,
            )

            # Write task entity to MongoDB for poll-based tracking
            if agent_task_repository is not None:
                from datetime import datetime, timezone
                _task_doc = {
                    "_id": task_key,
                    "run_id": run_id,
                    "step_id": step_id,
                    "agent_id": agent_id,
                    "agent_url": agent_url,
                    "input": input_data,
                    "agent_config": agent_config_payload if isinstance(agent_config_payload, dict) else {},
                    "status": "pending",
                    "loop_count": 0,
                    "max_loops": get_settings().agent_max_loops,
                    "outputs": [],
                    "created_at": datetime.now(timezone.utc),
                    "updated_at": datetime.now(timezone.utc),
                }
                try:
                    await agent_task_repository.save_task(_task_doc)
                except Exception as _e:
                    logger.warning("[step '%s'] failed to save agent task: %s", step_id, _e)

            # Write PVC lease for TTL cleanup
            pvc_mount_point = step.get("pvc_mount_point")
            if pvc_mount_point and pvc_lease_repository is not None:
                from datetime import datetime, timezone
                from app.runtime.pvc_manager import parse_ttl
                pvc_name = step.get("pvc_name") or f"pvc-{run_id[:12]}"
                ttl = parse_ttl(step.get("pvc_ttl", "1h"))
                expires_at = datetime.now(timezone.utc) + ttl
                lease = {
                    "pvc_name": pvc_name,
                    "namespace": settings.agent_namespace if settings else "default",
                    "run_id": run_id,
                    "expires_at": expires_at,
                    "created_at": datetime.now(timezone.utc),
                }
                try:
                    await pvc_lease_repository.save(lease)
                except Exception as _exc:
                    logger.warning("Failed to save PVC lease for %s: %s", pvc_name, _exc)

        else:
            # Retrieve real agent_url from task repository for resume path
            _stored_task = None
            if agent_task_repository is not None:
                _stored_task = await agent_task_repository.get_task(task_key)
            if _stored_task and _stored_task.get("agent_url"):
                agent_url = _stored_task["agent_url"]
            else:
                # Fall back to runtime lookup (only if method is a coroutine function)
                import inspect as _inspect
                _get_url_fn = getattr(runtime, "get_agent_url_for_run", None)
                agent_url = await _get_url_fn(agent_def, run_id) if _get_url_fn is not None and _inspect.iscoroutinefunction(_get_url_fn) else None
            if not agent_url:
                # Stale pod from a failed spawn (e.g. helm timeout before task was saved).
                # Terminate it and fall through to a fresh spawn below.
                logger.warning(
                    "[step '%s'] agent_url not found for run '%s' — stale pod detected, terminating and respawning",
                    step_id, run_id,
                )
                _terminate_fn = getattr(runtime, "terminate_by_run_id", None)
                if _terminate_fn is not None:
                    try:
                        await _terminate_fn(agent_def, run_id)
                    except Exception as _te:
                        logger.warning("[step '%s'] terminate_by_run_id failed: %s", step_id, _te)
                _is_resume = False
                agent_url = await runtime.spawn(agent_def, step, run_id, callback_base_url, extra_env=resolved_env_vars)
                logger.info("[step '%s'] agent server respawned at %s", step_id, agent_url)
                container_callback_url = runtime.rewrite_callback_url(callback_base_url)
                try:
                    async with httpx.AsyncClient() as client:
                        resp = await client.post(
                            f"{agent_url}/start",
                            json={
                                "run_id": run_id,
                                "task_id": task_key,
                                "input": input_data,
                                "callback_url": container_callback_url,
                                "agent_config": agent_config_payload,
                            },
                            timeout=10.0,
                        )
                        resp.raise_for_status()
                except Exception as exc:
                    try:
                        await runtime.terminate(agent_url)
                    except Exception:
                        pass
                    raise RuntimeError(
                        f"[step '{step_id}'] Failed to start respawned agent at {agent_url}: {exc}"
                    ) from exc
                if agent_task_repository is not None:
                    from datetime import datetime, timezone
                    _task_doc = {
                        "_id": task_key,
                        "run_id": run_id,
                        "step_id": step_id,
                        "agent_id": agent_id,
                        "agent_url": agent_url,
                        "input": input_data,
                        "agent_config": agent_config_payload if isinstance(agent_config_payload, dict) else {},
                        "status": "pending",
                        "loop_count": 0,
                        "max_loops": get_settings().agent_max_loops,
                        "outputs": [],
                        "created_at": datetime.now(timezone.utc),
                        "updated_at": datetime.now(timezone.utc),
                    }
                    try:
                        await agent_task_repository.save_task(_task_doc)
                    except Exception as _e:
                        logger.warning("[step '%s'] failed to save agent task on respawn: %s", step_id, _e)
            else:
                logger.info("[step '%s'] resuming run '%s' (container already running)", step_id, run_id)

        # --- 5c. Pull-based polling: poll agent every N seconds until finished/failed/idle ---
        _poll_interval = get_settings().agent_poll_interval_seconds
        _max_loops = get_settings().agent_max_loops
        _loop_count = 0
        raw_output: dict = {}

        while True:
            await asyncio.sleep(_poll_interval)
            try:
                async with httpx.AsyncClient() as _hc:
                    _poll_resp = await _hc.get(f"{agent_url}/poll", timeout=10.0)
                    _poll_resp.raise_for_status()
                    _poll_data = _poll_resp.json()
            except Exception as _poll_exc:
                logger.warning("[step '%s'] poll failed: %s", step_id, _poll_exc)
                _loop_count += 1
                if _loop_count >= _max_loops and agent_task_repository is not None:
                    await agent_task_repository.update_task(task_key, {"status": "failed"})
                if _loop_count >= _max_loops:
                    raise RuntimeError(f"[step '{step_id}'] agent unreachable after {_max_loops} poll attempts") from _poll_exc
                continue

            _poll_status = _poll_data.get("status", "idle")
            _poll_outputs = _poll_data.get("outputs", [])

            if agent_task_repository is not None and _poll_outputs:
                try:
                    await agent_task_repository.append_outputs(task_key, _poll_outputs)
                except Exception as _e:
                    logger.warning("[step '%s'] failed to append agent task outputs: %s", step_id, _e)

            # Cache final output from every poll cycle — the "final" output may arrive
            # while status is still "working" (task_store marks it sent before the
            # in-memory state["status"] flips to "done"), so we must capture it here
            # rather than waiting until the "finished" poll cycle (which may see outputs=[]).
            if not raw_output:
                for _out in _poll_outputs:
                    if _out.get("type") == "final":
                        raw_output = _out.get("content", {})
                        break

            # Forward progress messages to run state so the UI can see them.
            if run_repository is not None and _poll_outputs:
                _progress_msgs = [
                    out["content"]["message"]
                    for out in _poll_outputs
                    if out.get("type") == "progress"
                    and isinstance(out.get("content"), dict)
                    and out["content"].get("message")
                    and not out["content"]["message"].startswith("__")
                ]
                if _progress_msgs:
                    try:
                        _run = await run_repository.get(run_id)
                        if _run is not None:
                            _progress_key = f"_agent_progress_{step_id}"
                            _progress_list = list((_run.state or {}).get(_progress_key, []))
                            _progress_list.extend(_progress_msgs)
                            _run.state = {**(_run.state or {}), _progress_key: _progress_list}
                            _run.touch()
                            await run_repository.update(_run)
                    except Exception:
                        pass  # progress is best-effort

            if _poll_status == "finished":
                # raw_output may already be set from an earlier poll cycle (race condition
                # where "final" output was consumed before status flipped to "finished").
                # Fall back to scanning _poll_outputs only if not already captured.
                if not raw_output:
                    for _out in reversed(_poll_outputs):
                        if _out.get("type") == "final":
                            raw_output = _out.get("content", {})
                            break
                if not raw_output:
                    # Final output may have been consumed by a previous poll cycle or
                    # missed due to a race — check the task repository as fallback.
                    if agent_task_repository is not None:
                        _stored = await agent_task_repository.get_task(task_key)
                        if _stored:
                            for _out in reversed(_stored.get("outputs", [])):
                                if isinstance(_out, dict) and _out.get("type") == "final":
                                    raw_output = _out.get("content", {})
                                    logger.info("[step '%s'] recovered final output from task repository", step_id)
                                    break
                    if not raw_output:
                        logger.warning("[step '%s'] finished status but no 'final' output found in poll outputs or task repository", step_id)
                if agent_task_repository is not None:
                    await agent_task_repository.update_task(task_key, {"status": "finished"})
                break

            if _poll_status == "failed":
                if agent_task_repository is not None:
                    await agent_task_repository.update_task(task_key, {"status": "failed"})
                raise RuntimeError(f"[step '{step_id}'] agent reported failure")

            if _poll_status == "idle":
                # Agent lost the task — meta LLM recovery
                if use_meta_llm:
                    from app.services.agent_poller import _meta_llm_recovery
                    _task_for_recovery = {"input": input_data, "outputs": _poll_outputs}
                    if agent_task_repository is not None:
                        _stored_task = await agent_task_repository.get_task(task_key)
                        if _stored_task:
                            _task_for_recovery = _stored_task
                    _is_complete = await _meta_llm_recovery(_task_for_recovery, settings)
                    if _is_complete:
                        for _out in reversed(_task_for_recovery.get("outputs", [])):
                            if isinstance(_out, dict) and _out.get("type") == "final":
                                raw_output = _out.get("content", {})
                                break
                        if agent_task_repository is not None:
                            await agent_task_repository.update_task(task_key, {"status": "finished"})
                        break
                _loop_count += 1
                if _loop_count >= _max_loops:
                    if agent_task_repository is not None:
                        await agent_task_repository.update_task(task_key, {"status": "failed"})
                    raise RuntimeError(f"[step '{step_id}'] agent idle after {_max_loops} recovery attempts")
                # Resend task
                logger.info("[step '%s'] resending task to agent (loop %d/%d)", step_id, _loop_count, _max_loops)
                if agent_task_repository is not None:
                    await agent_task_repository.update_task(task_key, {"loop_count": _loop_count})
                try:
                    async with httpx.AsyncClient() as _hc2:
                        _restart_resp = await _hc2.post(
                            f"{agent_url}/start",
                            json={"run_id": run_id, "task_id": task_key, "input": input_data, "callback_url": container_callback_url, "agent_config": agent_config_payload},
                            timeout=10.0,
                        )
                        _restart_resp.raise_for_status()
                except Exception as _restart_exc:
                    logger.warning("[step '%s'] resend failed: %s", step_id, _restart_exc)
                continue
            # status == "working" or unknown — keep polling

        # After poll loop: either park as warm pod or terminate.
        if warm_pod_repository is not None and runtime_type == "k8s":
            from datetime import datetime, timezone, timedelta
            from app.infrastructure.persistence.mongo import WarmPodRecord
            _now = datetime.now(timezone.utc)
            _release_name = runtime._release_name(agent_def, run_id) if hasattr(runtime, "_release_name") else ""
            try:
                await warm_pod_repository.upsert(WarmPodRecord(
                    run_id=run_id,
                    agent_id=agent_id,
                    agent_url=agent_url,
                    release_name=_release_name,
                    created_at=_now,
                    expires_at=_now + timedelta(hours=24),
                ))
                logger.info("[step '%s'] parked warm pod at %s (release=%s)", step_id, agent_url, _release_name)
            except Exception as _wp_exc:
                logger.warning("[step '%s'] failed to upsert warm pod record: %s — terminating instead", step_id, _wp_exc)
                if hasattr(runtime, "terminate_by_run_id"):
                    await runtime.terminate_by_run_id(agent_def, run_id)
                else:
                    try:
                        await runtime.terminate(agent_url)
                    except Exception as _exc:
                        logger.warning("[step '%s'] failed to terminate agent: %s", step_id, _exc)
        else:
            # Terminate using run_id label — works whether _containers is populated or not.
            if hasattr(runtime, "terminate_by_run_id"):
                await runtime.terminate_by_run_id(agent_def, run_id)
            else:
                try:
                    await runtime.terminate(agent_url)
                except Exception as _exc:
                    logger.warning("[step '%s'] failed to terminate agent: %s", step_id, _exc)

        logger.info(
            "[step '%s'] agent run '%s' resumed, output keys: %s",
            step_id, run_id, list(raw_output),
        )
        return raw_output

    # A limited runtime (max_concurrency) runs this step only once it has a slot.
    from app.application.concurrency import ConcurrencySlot, queue_reporter, runtime_for
    from app.steps.acp_executor import _ProgressSink
    _rt_key, _rt_limit = await runtime_for(agent_def, None, agent_backend)
    _sink = _ProgressSink(run_repository, run_id, step_id)
    _on_wait, _on_acquired = queue_reporter(_sink, step_id, _rt_key, _rt_limit, agent_id)
    _slot = ConcurrencySlot(
        _rt_key, _rt_limit,
        {"id": task_key, "run_id": run_id, "step_id": step_id, "agent_id": agent_id, "workflow_id": workflow_id},
        ttl_s=float(getattr(settings, "agent_concurrency_ttl_s", 120)),
        poll_s=float(getattr(settings, "agent_concurrency_poll_s", 2.0)),
        on_wait=_on_wait, on_acquired=_on_acquired,
    )
    try:
        await _slot.acquire()
        from app.steps.agent_start import fire_agent_on_start
        await fire_agent_on_start()
        raw_output = await _drive_http_poll()
    finally:
        if _slot.gated:
            await _slot.release()
            await _sink.flush()
            await _sink.set_state(f"_queue_wait_{step_id}", None)

    await _revoke_step_grant(settings, task_key)
    return await _finalize_agent_output(
        step, raw_output, input_data, settings,
        run_id=run_id, run_repository=run_repository, use_meta_llm=use_meta_llm,
    )



async def _revoke_step_grant(settings: Any, task_key: str) -> None:
    """The step is over: its broker grant stops working now, not at ``exp``."""
    from app.application.agent_broker import broker_active

    if not broker_active(settings):
        return
    try:
        from app.infrastructure.auth.agent_grant import revoke_scope

        await revoke_scope(task_key)
    except Exception:  # noqa: BLE001
        logger.exception("could not revoke the broker grant of %s", task_key)


async def _clear_pending_question(run_repository: Any, run_id: str) -> None:
    try:
        run = await run_repository.get(run_id)
        if run and "_pending_question" in (run.state or {}):
            run.state = {k: v for k, v in run.state.items() if k != "_pending_question"}
            run.touch()
            await run_repository.update(run)
    except Exception:
        logger.debug("clearing the pending question of run %s failed", run_id, exc_info=True)


def _partial_mapping(step: dict[str, Any], raw_output: dict[str, Any]) -> dict[str, Any]:
    """What of a failed agent's output still maps to workflow state (shown in the UI)."""
    mapping: dict[str, str] | None = step.get("output_mapping")
    output_key: str | None = step.get("output_key")
    if mapping:
        return {wk: raw_output[ak] for ak, wk in mapping.items() if ak in raw_output}
    if output_key and "result" in raw_output:
        return {output_key: raw_output["result"]}
    return {}


async def _finalize_agent_output(
    step: dict[str, Any],
    raw_output: dict[str, Any],
    input_data: dict[str, Any],
    settings: "Settings",
    *,
    run_id: str,
    run_repository: Any = None,
    use_meta_llm: bool = True,
) -> dict[str, Any]:
    """Turn an agent's raw final output into the step's state update.

    Shared by every agent protocol: structured-output extraction, the
    unanswered-question gate, the meta-LLM quality gate and output mapping
    do not depend on how the agent was driven.
    """
    step_id: str = step["id"]
    from app.steps import agent_outcome as _outcome

    # The agent's own verdict (a STEP_STATUS line), stripped from the text so
    # the structured extraction below still parses what is left.
    raw_output, _agent_status, _agent_reason = _outcome.extract_status(raw_output)
    # --- 5d-pre. Extract structured output from free-form "result" text ---
    # Agent pod frameworks wrap Claude's response in {"result": "...", "token_usage": {...}}
    # even when the Output Protocol or system prompt instructed Claude to return structured
    # data.  When the step has output_mapping and the raw output is just {"result": "text"},
    # try to parse that text as JSON or YAML so the structured fields reach output_mapping.
    _pre_output_mapping = step.get("output_mapping") or {}
    _expected_keys = set(_pre_output_mapping.keys())
    if (
        _expected_keys
        and isinstance(raw_output.get("result"), str)
        and not any(k in raw_output for k in _expected_keys)
    ):
        import json as _json, re as _re
        _result_text = raw_output["result"].strip()

        def _try_parse(text: str) -> dict | None:
            """Try JSON then YAML; return dict if any expected key found."""
            # JSON attempt
            try:
                _p = _json.loads(text)
                if isinstance(_p, dict) and any(k in _p for k in _expected_keys):
                    return _p
            except Exception:
                pass
            # YAML attempt (agent system prompts often instruct YAML output)
            try:
                import yaml as _yaml
                _p = _yaml.safe_load(text)
                if isinstance(_p, dict) and any(k in _p for k in _expected_keys):
                    return _p
            except Exception:
                pass
            return None

        # Try: yaml/json code fence, then raw text
        _parsed_out: dict | None = None
        _fence = _re.search(
            r"```(?:yaml|json)?\s*\n?(.*)\n?\s*```", _result_text, _re.DOTALL | _re.IGNORECASE
        )
        if _fence:
            _parsed_out = _try_parse(_fence.group(1).strip())
        if _parsed_out is None:
            _parsed_out = _try_parse(_result_text)

        if _parsed_out is None:
            # Log the raw result so we can diagnose why extraction failed.
            logger.warning(
                "[step '%s'] could not extract structured output from 'result' text "
                "(output_mapping has %d fields). Raw result (first 500 chars): %r",
                step_id, len(_pre_output_mapping), _result_text[:500],
            )
        else:
            logger.info(
                "[step '%s'] extracted structured output from 'result' text "
                "(%d/%d output_mapping fields matched)",
                step_id,
                sum(1 for k in _pre_output_mapping if k in _parsed_out),
                len(_pre_output_mapping),
            )
            raw_output = {
                **_parsed_out,
                **{k: v for k, v in raw_output.items() if k not in _parsed_out and k != "result"},
            }
            # A step_status inside the structured answer counts too.
            raw_output, _parsed_status, _parsed_reason = _outcome.extract_status(raw_output)
            if _parsed_status is not None:
                _agent_status, _agent_reason = _parsed_status, _parsed_reason

    # --- 5d. Surface unanswered clarify-tool question, then meta-LLM ---
    # If the agent called the clarify tool but nobody answered (timeout or skip),
    # _pending_question is still set in the run's DB state. Re-surface it as an
    # ask_context interrupt so the UI and Slack can handle it properly — bypassing
    # meta-LLM which would otherwise decide "proceed" on the partial output.
    _surfaced_pending = False

    # Deterministic context-sufficiency gate — no LLM needed.
    # Ideally agents use the clarify tool mid-run so they always exit with
    # context_sufficient=True.  This gate is a safety net for agents that
    # still return context_sufficient=False in their final output.
    if not raw_output.get("context_sufficient", True):
        questions = raw_output.get("questions", [])
        if isinstance(questions, list) and questions:
            logger.warning(
                "[step '%s'] context_sufficient=False in final output — agent should use "
                "the clarify tool instead of exiting; surfacing %d question(s): %s",
                step_id, len(questions), questions,
            )
            if step.get("questions_mode") == "return":
                raise AgentNeedsInput([str(q) for q in questions])
            answers = interrupt({"type": "ask_context", "questions": questions})
            if isinstance(answers, dict) and answers:
                raw_output = {**raw_output, "_clarification_answers": answers}
            _surfaced_pending = True

    if run_repository is not None:
        try:
            fresh_run = await run_repository.get(run_id)
            pending_q = (fresh_run.state or {}).get("_pending_question") if fresh_run else None
        except Exception:
            pending_q = None
        if pending_q:
            question_text = (
                pending_q.get("question", str(pending_q))
                if isinstance(pending_q, dict) else str(pending_q)
            )
            logger.info(
                "[step '%s'] unanswered clarify question detected — surfacing as ask_context",
                step_id,
            )
            if step.get("questions_mode") == "return":
                await _clear_pending_question(run_repository, run_id)
                raise AgentNeedsInput([question_text])
            answers = interrupt({"type": "ask_context", "questions": [question_text]})
            if isinstance(answers, dict) and answers:
                raw_output = {**raw_output, "_clarification_answers": answers}
            # Clear the marker so it doesn't re-trigger on the next resume
            try:
                r2 = await run_repository.get(run_id)
                if r2 and "_pending_question" in (r2.state or {}):
                    r2.state = {k: v for k, v in r2.state.items() if k != "_pending_question"}
                    r2.touch()
                    await run_repository.update(r2)
            except Exception:
                pass
            _surfaced_pending = True

    # --- 5a. Deterministic outcome (no LLM): refused/truncated turn, the
    # agent's own failure report, no output, structured success_criteria.
    if not _surfaced_pending:
        _why = _outcome.deterministic_failure(step, raw_output, _agent_status, _agent_reason)
        if _why:
            _failed_mapped = _partial_mapping(step, raw_output)
            _apply_usage_keys(_failed_mapped, step_id, raw_output, None)
            raise AgentStepFailed(
                f"[step '{step_id}'] {_why}", reason=_why, mapped_result=_failed_mapped,
                needs_human=_agent_status in _outcome.NEEDS_HUMAN_STATUSES,
            )

    # --- 5b. Meta-LLM step evaluation ---
    # Run BEFORE output_mapping validation so the quality gate fires even when
    # the agent returned plain text instead of structured fields.  This produces
    # a meaningful "meta-LLM rejected: <reason>" error rather than the opaque
    # "expected fields not found" message, and prevents downstream steps from
    # running on obviously bad output.
    _meta_llm_verdict: dict[str, Any] | None = None
    _meta_llm_usage: dict[str, int] | None = None
    if use_meta_llm and not _surfaced_pending:
        _sc = _outcome.criteria_text(step.get("success_criteria")) if isinstance(step, dict) else None
        _fc = step.get("fail_criteria") if isinstance(step, dict) else None
        logger.info(
            "[step '%s'] running meta-LLM evaluation (success_criteria=%r, fail_criteria=%r)",
            step_id, _sc, _fc,
        )
        _eval = await _meta_llm_evaluate(raw_output, input_data, step_id, settings, _sc, _fc)
        logger.info(
            "[step '%s'] meta-LLM result: passed=%s reason=%r",
            step_id, _eval["passed"], _eval.get("reason"),
        )
        _meta_llm_usage = _eval.get("usage")
        # Store the meta-LLM verdict regardless of pass/fail so the UI can
        # always show what the quality gate decided and why.
        _meta_llm_verdict = {
            "passed": _eval["passed"],
            "reason": _eval.get("reason", ""),
        }
        if not _eval["passed"]:
            _rejection_reason = _eval["reason"]
            _rej_output_mapping: dict[str, str] | None = step.get("output_mapping")
            _rej_output_key: str | None = step.get("output_key")
            if _rej_output_mapping:
                _mapped_for_rejection: dict[str, Any] = {
                    wk: raw_output[ak]
                    for ak, wk in _rej_output_mapping.items()
                    if ak in raw_output
                }
            elif _rej_output_key and "result" in raw_output:
                _mapped_for_rejection = {_rej_output_key: raw_output["result"]}
            else:
                _mapped_for_rejection = {}
            _apply_usage_keys(_mapped_for_rejection, step_id, raw_output, _meta_llm_usage)
            raise MetaLLMRejectionError(
                _rejection_reason,  # clean reason — no step-id prefix noise
                mapped_result=_mapped_for_rejection,
                reason=_rejection_reason,
            )

    # Deterministic fail when output_mapping is set but nothing matched.
    # The agent returned unstructured output (e.g. {"result": "text"}) AND
    # YAML/JSON extraction above couldn't find any expected fields.
    # Check for empty/minimal output separately — that's an agent execution
    # failure (max iterations, tool errors), not a contract violation.
    _output_mapping_check = step.get("output_mapping") or {}
    if (
        not _surfaced_pending
        and _output_mapping_check
        and not any(k in raw_output for k in _output_mapping_check)
        and "context_sufficient" not in raw_output
    ):
        _result_val = raw_output.get("result", "")
        _raw_snippet = str(_result_val or raw_output)[:5000]
        _token_usage = raw_output.get("token_usage", {})
        _output_tokens = _token_usage.get("output_tokens", 0) if isinstance(_token_usage, dict) else 0
        # "(no output)" is LangGraph's fallback when the ReAct loop ends
        # without a final AI message (max iterations hit, context overflow, etc.)
        _is_framework_empty = (not _result_val) or _result_val.strip() in ("", "(no output)", "None", "null")
        if _is_framework_empty:
            _extra = (
                f"Token usage suggests agent worked ({_output_tokens:,} output tokens) "
                "but hit max iterations or context limit before producing structured output. "
                if _output_tokens > 100 else
                "Agent may not have run successfully. "
            )
            raise RuntimeError(
                f"[step '{step_id}'] Agent returned no usable output. "
                f"{_extra}"
                f"Token usage: {_token_usage}"
            )
        # Use MetaLLMRejectionError so the UI can display the raw output alongside
        # the error — the agent may have returned a valid message (e.g. "Jira unavailable")
        # that is useful to show even though it didn't match the structured schema.
        _raw_mapped: dict[str, Any] = {}
        _apply_usage_keys(_raw_mapped, step_id, raw_output, _meta_llm_usage)
        raise MetaLLMRejectionError(
            f"Agent returned unstructured output — expected fields {list(_output_mapping_check)} not found. "
            f"Agent said: {_raw_snippet}",
            mapped_result=_raw_mapped,
            reason=f"Agent returned plain text instead of structured output. Agent said: {_raw_snippet}",
        )

    # Every field the output protocol asked for (or success_criteria.required)
    # must be there: a missing one renders downstream templates empty.
    if not _surfaced_pending and raw_output.get("context_sufficient", True) is not False:
        _missing = [k for k in _outcome.required_output_keys(step) if k not in raw_output]
        if _missing:
            _why = f"the agent's output is missing required field(s) {_missing}"
            _failed_mapped = _partial_mapping(step, raw_output)
            _apply_usage_keys(_failed_mapped, step_id, raw_output, _meta_llm_usage)
            raise AgentStepFailed(f"[step '{step_id}'] {_why}", reason=_why, mapped_result=_failed_mapped)

    # Fail fast when the agent returned {"error": "...", "token_usage": {...}} with no
    # "result" key — this is the framework's error format (max iterations, API error, etc.).
    # Without this check, the error dict would be stored as the output_key value and the
    # workflow would continue with garbage data.
    if not _surfaced_pending and isinstance(raw_output, dict):
        _agent_error_msg = raw_output.get("error")
        if _agent_error_msg and not raw_output.get("result"):
            raise RuntimeError(
                f"[step '{step_id}'] Agent reported error: {_agent_error_msg}. "
                f"Token usage: {raw_output.get('token_usage', {})}"
            )

    # --- 6. Map output back to workflow state ---
    output_mapping: dict[str, str] | None = step.get("output_mapping")
    output_key: str | None = step.get("output_key")

    _final_meta_llm_usage = locals().get("_meta_llm_usage")

    if output_mapping:
        # Map individual agent output keys back to workflow state keys.
        # {agent_key: workflow_key}
        result: dict[str, Any] = {
            workflow_key: raw_output[agent_key]
            for agent_key, workflow_key in output_mapping.items()
            if agent_key in raw_output
        }
        # Always preserve token usage regardless of output_mapping declaration.
        # Agent-LLM, post-compact meta-LLM, and backend judge usage are kept as
        # three separate buckets — never merged into one another.
        _apply_usage_keys(result, step_id, raw_output, _final_meta_llm_usage)
    elif output_key:
        if isinstance(raw_output, dict) and "result" in raw_output:
            # Agent sent {"result": "...", "token_usage": {...}} — extract result key
            result = {output_key: raw_output["result"]}
            _apply_usage_keys(result, step_id, raw_output, _final_meta_llm_usage)
        elif isinstance(raw_output, dict) and len(raw_output) == 1:
            result = {output_key: next(iter(raw_output.values()))}
            _apply_usage_keys(result, step_id, raw_output, _final_meta_llm_usage)
        else:
            result = {output_key: raw_output}
    else:
        # No mapping configured — merge all agent output keys directly into state.
        result = raw_output

    # Where the step's workspace archive is and which files it changed there.
    if isinstance(raw_output, dict) and isinstance(raw_output.get("workspace"), dict):
        result[f"_workspace_{step_id}"] = raw_output["workspace"]

    # Always surface the meta-LLM verdict so the UI shows full transparency on
    # every step — not just failed ones. The agent's full raw output (including
    # every tool invocation) is already tracked via _agent_progress; no need to
    # duplicate the final result text here.
    if _meta_llm_verdict is not None:
        result["_meta_llm_result"] = _meta_llm_verdict

    return result
