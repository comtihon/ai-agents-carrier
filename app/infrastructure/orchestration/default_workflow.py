"""Default chat agent — the entry point for all copilot chat interactions.

A ReAct-style LangGraph agent backed by the bundled workflow_assistant.yaml
config.  This is the platform's *internal* agent: it runs in-process and builds
the platform itself — workflows, agent definitions and data sources — rather
than delegating that to an external service.  Alongside the platform CRUD tools
it gets an ask_user tool that pauses execution via interrupt() to collect
clarifying answers, and the tools of every configured MCP server (optionally
narrowed by ``mcp_servers`` in the YAML config), which is what lets it act on
Jira/GitHub/Slack and on the ``datasources`` server's published operations.

The tool list is resolved per invocation, not frozen at build time: MCP servers
are (re)connected while the process runs — notably ``datasources``, whose tool
list changes whenever a data source is saved — and the agent must see the tools
that exist *now*.

The system prompt and LLM provider are loaded from the YAML config so the
agent can be customised without code changes.
"""
from __future__ import annotations

import json
import logging
from typing import TYPE_CHECKING, Annotated, Any

from copilotkit import CopilotKitState
from langchain_core.language_models import BaseChatModel
from langchain_core.messages import AIMessage, ToolMessage
from langchain_core.tools import tool
from langgraph.checkpoint.base import BaseCheckpointSaver
from langgraph.checkpoint.memory import MemorySaver
from langgraph.graph import END, START, StateGraph
from langgraph.graph.message import add_messages
from langgraph.prebuilt import ToolNode
from langgraph.types import RunnableConfig, interrupt

from app.application import management_tools as core
from app.application import run_control
from app.application.management_tools import ManagementDeps, _spawn_background
from app.application.run_control import RunControlError
from app.infrastructure.orchestration.yaml_graph import stream_graph_to_pause

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

    from langchain_core.tools import BaseTool

    from app.infrastructure.config.graph_loader import YamlGraphRegistry
    from app.infrastructure.persistence.agent_backend import AgentDefinitionBackend
    from app.infrastructure.persistence.data_artifact_backend import DataArtifactBackend
    from app.infrastructure.persistence.data_source_backend import DataSourceDefinitionBackend
    from app.infrastructure.persistence.event_backend import EventDefinitionBackend
    from app.infrastructure.persistence.mongo import MongoGraphRunRepository
    from app.infrastructure.persistence.workflow_backend import WorkflowDefinitionBackend
    from app.infrastructure.tools.mcp_client import McpToolsProvider

logger = logging.getLogger(__name__)


_DEFAULT_SYSTEM_PROMPT = """\
You are the Workflow Assistant for this workflow automation platform.
Use your tools to help users run, inspect, and understand workflows.
"""


# ---------------------------------------------------------------------------
# State
# ---------------------------------------------------------------------------

class AssistantState(CopilotKitState, total=False):  # type: ignore[misc]
    messages: Annotated[list, add_messages]


# ---------------------------------------------------------------------------
# Factory
# ---------------------------------------------------------------------------

def build_default_workflow(
    llm: BaseChatModel,
    registry: "YamlGraphRegistry",
    run_repository: "MongoGraphRunRepository",
    checkpointer: BaseCheckpointSaver | None = None,
    agent_config: dict | None = None,
    workflow_backend: "WorkflowDefinitionBackend | None" = None,
    refresh_runner: "Callable[[str], Awaitable[None]] | None" = None,
    agent_backend: "AgentDefinitionBackend | None" = None,
    data_source_backend: "DataSourceDefinitionBackend | None" = None,
    event_backend: "EventDefinitionBackend | None" = None,
    data_artifact_backend: "DataArtifactBackend | None" = None,
    refresh_datasources: "Callable[[], Awaitable[None]] | None" = None,
    mcp_tools_provider: "McpToolsProvider | None" = None,
    container: Any | None = None,
):
    """Build and compile the default ReAct chat agent.

    ``container`` is the ApplicationContainer.  It is optional: the run-control
    tools (terminate/retry/restart/approve/reject) need it and are only
    registered when it is passed, so callers that build the agent without a
    container (tests, embedded uses) keep the CRUD tool set unchanged.
    """

    config = agent_config or {}
    system_prompt_template = config.get("system_prompt", _DEFAULT_SYSTEM_PROMPT).strip()
    # Optional allow-list of MCP server names; None (the default) means every
    # configured server. An empty list means "no MCP tools at all".
    raw_servers = config.get("mcp_servers")
    allowed_mcp_servers: set[str] | None = (
        {str(s) for s in raw_servers} if isinstance(raw_servers, list) else None
    )

    # ── tools ────────────────────────────────────────────────────────────────

    # Every platform tool below is a thin wrapper over the shared cores in
    # app.application.management_tools — the same functions back the
    # /mcp/management MCP surface, so the two can never drift apart.  Only the
    # names, signatures and docstrings live here: those are the LLM-facing
    # contract of this agent.
    deps = ManagementDeps(
        registry=registry,
        run_repository=run_repository,
        workflow_backend=workflow_backend,
        agent_backend=agent_backend,
        data_source_backend=data_source_backend,
        event_backend=event_backend,
        data_artifact_backend=data_artifact_backend,
        # The container's executor when there is one: the sheet-binding tools
        # (probe, preview, retest) make real Sheets calls, and only that
        # executor holds the data stream store every data source result is
        # written to. Without it they fail with "no data stream store is
        # configured" rather than reading the sheet.
        data_source_executor=getattr(container, "data_source_executor", None),
        # Same store the HTTP download route uses, so read_run_data_artifact
        # can return an artifact's bytes here as well.
        stream_store=getattr(container, "stream_store", None),
        # The script library (set_resource_visibility and delete_team reach
        # scripts too) and the user/team directory for the team tools.
        script_backend=getattr(container, "script_backend", None),
        team_directory=getattr(container, "team_directory", None),
        runtime_pool_backend=getattr(container, "runtime_pool_backend", None),
        refresh_runner=refresh_runner,
        refresh_datasources=refresh_datasources,
    )

    @tool
    def list_workflows() -> str:
        """List all available workflow IDs, names, and descriptions."""
        return core.list_workflows(deps)

    @tool
    async def run_workflow(workflow_id: str, request: str) -> str:
        """Start a workflow run.

        Args:
            workflow_id: The workflow ID (from list_workflows).
            request: A detailed description of the task to execute.

        Returns:
            JSON with run_id, workflow_id, workflow_name, and __event__ = workflow_started.
        """
        # stream_graph_to_pause is passed explicitly so that this module's
        # binding (the one tests patch) is the one the core calls.
        return await core.run_workflow(
            deps, workflow_id, request, stream_fn=stream_graph_to_pause
        )

    @tool
    async def list_runs(workflow_id: str | None = None, limit: int = 10) -> str:
        """List recent workflow runs.

        Args:
            workflow_id: Filter to a specific workflow (optional).
            limit: Maximum number of runs to return (default 10).
        """
        return await core.list_runs(deps, workflow_id, limit)

    @tool
    async def get_run(run_id: str) -> str:
        """Get detailed status and step-level output for a specific workflow run.

        Args:
            run_id: The run ID to inspect.
        """
        return await core.get_run(deps, run_id)

    @tool
    async def list_run_data(run_id: str, include_datasource: bool = False) -> str:
        """List the files a run made available for download.

        A `data` step records the data it names in the run's download
        manifest; this is that manifest. Each entry gives the artifact id, the
        selection name, the format, the record count and a download URL for
        the bytes. An entry marked INCOMPLETE is a truncated prefix of the
        data, not the whole answer — never describe one as complete.

        With include_datasource, the raw data source results this run fetched
        are listed too, in the same shape and marked origin=datasource. Those
        are not pinned: they are swept on the ordinary stream TTL at the expiry
        each entry states, and the download then returns 410. Download either
        kind with the URL in its entry, or inspect one with
        get_run_data_artifact.

        Args:
            run_id: The run to list downloadable data for.
            include_datasource: Also list the raw data source results in the
                run's state (default false, curated exports only).
        """
        return await core.list_run_data(deps, run_id, include_datasource)

    @tool
    async def get_run_data_artifact(run_id: str, artifact_id: str) -> str:
        """Get one downloadable artifact's metadata and its download URL.

        Returns the selection name, origin, format, filename, shape, record
        count, stored size, whether the data is a truncated prefix, when it
        expires, and the URL the bytes are fetched from. Works for a curated
        `data` step export and for a raw data source result alike. The bytes
        themselves are not returned here — download them from that URL.

        Args:
            run_id: The run the artifact belongs to.
            artifact_id: The artifact id (from list_run_data).
        """
        return await core.get_run_data_artifact(deps, run_id, artifact_id)

    @tool
    async def read_run_data_artifact(
        run_id: str,
        artifact_id: str,
        offset: int = 0,
        limit: int = 200_000,
    ) -> str:
        """Read one artifact's actual content, paged.

        This is how an MCP client gets the bytes: the Download URL that
        get_run_data_artifact reports needs a Zitadel user token and rejects an
        API key, so it works from the carrier UI and not from here.

        Content comes back as text, which suits the three formats a `data` step
        produces (json, jsonl, csv). Paging is by BYTE offset and a page
        boundary may split a line or a multi-byte character — concatenate the
        pages before parsing. When the reply says more content follows, call
        again with the offset it gives.

        An artifact marked truncated is a prefix of the data, not the whole
        answer — never describe a read of one as complete.

        Args:
            run_id: The run the artifact belongs to.
            artifact_id: The artifact id (from list_run_data).
            offset: Byte offset to start at (default 0).
            limit: Maximum bytes to return (default and cap 200000).
        """
        return await core.read_run_data_artifact(
            deps, run_id, artifact_id, offset, limit
        )

    @tool
    async def list_pending_approvals(limit: int = 20) -> str:
        """List destructive operations waiting for approval, newest first.

        Each entry gives the case id, the change kind, the data source and
        operation, how many rows it would affect, the workflow and run it
        belongs to, and the meta-LLM's verdict where it formed one. Read one in
        full with get_approval before deciding it — a case can be a generated
        write whose values were produced by a language model, and that is only
        visible in the full case.

        Args:
            limit: Maximum cases to return (default 20, capped at 50).
        """
        return await core.list_pending_approvals(deps, limit)

    @tool
    async def get_approval(case_id: str) -> str:
        """Read one approval case in full, before approving or rejecting it.

        Returns the operation and its blast radius, the `details` map (which
        states whether generated code produced the values), the cell-level
        sample of what would change, the resolved targets and params, the
        meta-LLM verdict, and the veto deadline when it decided autonomously.

        Args:
            case_id: The approval case id (from list_pending_approvals).
        """
        return await core.get_approval(deps, case_id)

    @tool
    def ask_user(questions: list[str]) -> str:
        """Pause and ask the user clarifying questions before proceeding.

        Use this only when you genuinely cannot act without more information.
        Ask 1-3 focused questions.

        Args:
            questions: List of questions to ask the user.
        """
        answers: dict = interrupt({"type": "ask_context", "questions": questions})
        return "\n".join(
            f"Q: {q}\nA: {answers.get(str(i), '').strip()}"
            for i, q in enumerate(questions)
        )

    @tool
    async def get_workflow(workflow_id: str, include_steps: bool = True) -> str:
        """Read one workflow in full: its flags and its complete step list.

        Call this before update_workflow: that tool replaces the entire step
        list, so composing an update without the current steps can only
        overwrite them. Also the only way to see `use_storage`, which decides
        whether `storage` steps work at all.

        Args:
            workflow_id: The workflow id or name.
            include_steps: False for flags only, when the step list is long.
        """
        return await core.get_workflow(deps, workflow_id, include_steps)

    @tool
    async def create_workflow(
        workflow_id: str, name: str, description: str, steps_json: str,
        use_storage: bool = False, enabled: bool = True, use_meta_llm: bool = True,
        brain_access: str = "none",
        brain_write_prefixes: list[str] | str | None = None,
        fail_on_quota: bool = True,
        on_finish_json: str = "",
    ) -> str:
        """Create a new workflow definition and register it immediately.

        Args:
            workflow_id: Unique kebab-case identifier (e.g. "send-slack-report").
            name: Human-readable display name.
            description: What this workflow does.
            steps_json: JSON array of step objects. Each step must have "id" and "type".
                Supported types: http (webhook trigger), cron (scheduled trigger),
                llm (free-form LLM),
                mcp (single MCP tool call), human_approval (pause for approval),
                execute (OpenHands code execution), workflow (child workflow),
                http_call (outbound HTTP),
                pubsub_publish (publish one message: topic, optional project_id,
                data dict|string, attributes, output_key -> {message_id, topic};
                topic must match PUBSUB_PUBLISH_ALLOWED_TOPICS),
                sentry_trigger (Sentry webhook trigger, only when Sentry is
                configured: actions [created|unresolved|resolved|assigned|
                ignored|triggered], projects, levels, dedup_window_seconds,
                output_key default sentry_issue -> {issue_id, short_id, title,
                culprit, level, project, permalink, action, ...}),
                sentry (one Sentry operation on issue_id, default
                {sentry_issue.issue_id}: operation get_issue | get_latest_event
                | update_status (status resolved|resolvedInNextRelease|
                unresolved|ignored) | assign (assignee) | comment (text) |
                link_pr (pr_url, optional text, optional status)),
                github_trigger (first step of a workflow a GitHub routing rule
                starts; output_key default github_event -> the event subject:
                repo, pr_*, issue_number, issue_title, issue_body, comment_body, ...),
                github (one GitHub App operation on an issue or PR, repo/number
                default from github_event: operation get_issue | comment (text)
                | add_labels (labels) | remove_labels (labels) | merge (wait_seconds; PRs only, waits for green checks)),
                langgraph-agent, claude-agent (optional `runtime` = where this
                use runs: {kind: default|local|docker|k8s|runner|pool,
                runner_id, acp_agent, pool_id}; optional `addons` = addons for
                this use, overriding the agent's own of the same type),
                data_source (invoke a DataSourceDefinition operation),
                combined_datasource (ONE step that acquires and filters data
                through ordered `parts`: data_source | python | nested
                combined_datasource. Use it instead of chains of data_source /
                python steps and NEVER copy-paste "slot" steps per id: a
                data_source part whose param resolves to a list (e.g.
                `"id": "{cand[project_ids]}"`) is called once per element
                (bounded concurrency, results collected into one stream,
                per-element errors collected). To vary several params per call
                (e.g. one POST body per element) set `for_each:
                "{part_id[field]}"` to a list of param mappings, each merged
                over `params`. Parts reference earlier parts by
                id: `{part_id[field]}` in params; `parts["id"]` in python code;
                `stream: <part id>` gives python records(). Fields: output_key,
                parts [{id, type, source, operation, params, for_each,
                limit, concurrency, fail_on_error} | {id, type: python, script_id|code,
                stream} | {id, type: combined_datasource, parts, output}],
                optional `output: <part id>` (default last part). Example:
                {"id": "cands", "type": "combined_datasource", "output_key": "cands",
                 "parts": [{"id": "fetch", "type": "data_source", "source": "crm",
                 "operation": "list_projects", "params": {"status": [10]}},
                 {"id": "sel", "type": "python", "stream": "fetch",
                 "code": "output = {'ids': [r['id'] for r in records() if r['open']]}"},
                 {"id": "details", "type": "data_source", "source": "crm",
                 "operation": "get_project", "params": {"id": "{sel[ids]}"}}]}.
                Validated on save: unknown/forward part refs, missing sources,
                operations or scripts, destructive operations),
                dynamic (a meta-agent orchestrates a DAG of jobs on LangGraph:
                it plans the request or first gathers information, splits the
                work into planning/execution/validation/integration jobs across
                agents from `agent_pool`, grants each job the `datasources` it
                needs, and on a validator's change request or an agent's
                question answers, rewinds the DAG or rearranges it; every
                category is optional; set `plan` to author the job DAG yourself;
                fields: agent_pool [{agent_id, max_instances, categories,
                runtime, addons}],
                jobs {category: {min, max}}, datasources [{source_id,
                operations, description}], plan [{id, category, agent_id,
                prompt, depends_on, owns, datasources}], automation
                ask|plan|auto|bypass, limits {max_total_jobs, max_retries,
                max_rearrangements, max_replans, max_parallel}, repo {url,
                base_branch, verify}, shared_volume, github_repositories, dispatcher_instructions,
                output_key).
                Example: [{"id": "trigger", "type": "http"}, {"id": "classify", "type": "llm", "system_prompt": "...", "user_template": "...", "output_key": "verdict"}]
                Also available: storage (this workflow's own key/value state),
                slack (post/reply/read/DM/delete via a messaging provider),
                data (name data mid-workflow so a user can download it
                afterwards; `selections` is a list of {name, from, format},
                format jsonl|json|csv — it returns state unchanged).
            use_storage: Turn on this workflow's private key/value storage. Off by
                default, and a `storage` step in a workflow that has it off fails
                loudly rather than quietly not persisting -- so set it while
                creating, not afterwards.
            use_meta_llm: Whether the workflow may use the meta-LLM. On by
                default. Turn it off for a workflow that must stay fully
                deterministic -- a scheduled watchdog whose verdict is computed
                in `python` steps has no use for it.
            fail_on_quota: What a run does when an agent's runtime (or the
                meta-LLM's account) hits its usage limit or runs out of credits.
                True (default): the run fails at once. False: the run waits in
                that runtime's queue (status waiting_quota, nothing held in
                memory) and is resumed first come first served when the quota
                is back; without a known reset time it is tried every hour.
            brain_access: Shared company memory (gbrain) ceiling for this
                workflow's agent steps: "none" (default), "read" or "write".
                Each agent step gets the lower of this and the agent's own
                brain_access.
            brain_write_prefixes: Extra gbrain slug prefixes this workflow's
                agents may write under besides the carrier namespace, as a list
                or comma-separated string (e.g. "kb/initiatives/"). Only
                prefixes in the operator allowlist GBRAIN_WRITE_PREFIXES_ALLOWED
                take effect; needs brain_access "write" (workflow and agent).
            enabled: Pass False to create the workflow already disabled. A
                workflow carrying a `cron` or `pubsub` trigger is eligible to fire
                as soon as it is registered, so one that is not ready yet must be
                created disabled rather than disabled in a second call.
            on_finish_json: JSON array of clean-up steps that run once when a
                run ends (completed, failed, cancelled or rejected), also when the
                graph halted because a step failed. Types: github, sentry, slack,
                http_call, pubsub_publish, python, storage. Each may carry `when`
                (a condition over the final state plus run_status, run_error,
                failed_step, run_id). Ids must differ from the step ids. Omit for none.


        Canvas positions are computed from the graph -- a layered left-to-right
        layout where a `parallel` sits centred against its branches and a `join`
        against the branches arriving at it. Do not try to place nodes by hand;
        there is no parameter for it, and step order in the array is not a layout
        hint. Order the array for reading (trigger first, then the flow), and
        write the wiring explicitly with `next` / `routes` / `targets` -- a step
        that declares nothing falls through to the next array entry, and a graph
        laid out from edges shows exactly what that produced.
        """
        return await core.create_workflow(
            deps, workflow_id, name, description, steps_json,
            use_storage=use_storage, enabled=enabled, use_meta_llm=use_meta_llm,
            brain_access=brain_access, brain_write_prefixes=brain_write_prefixes,
            fail_on_quota=fail_on_quota, on_finish_json=on_finish_json or None,
        )

    @tool
    async def update_workflow(
        workflow_id: str,
        name: str | None = None,
        description: str | None = None,
        steps_json: str = "",
        enabled: bool | None = None,
        use_storage: bool | None = None,
        use_meta_llm: bool | None = None,
        relayout: bool = False,
        brain_access: str | None = None,
        brain_write_prefixes: list[str] | str | None = None,
        fail_on_quota: bool | None = None,
        on_finish_json: str = "",
    ) -> str:
        """Update an existing workflow definition (name, description, steps, enabled).

        Args:
            workflow_id: The workflow ID to update.
            name: New display name (omit to keep current).
            description: New description (omit to keep current).
            steps_json: JSON array replacing ALL steps (omit to keep current).
                Same step schema as create_workflow, including
                combined_datasource: use one combined_datasource step (ordered
                data_source / python / nested parts, list params looped per
                element) instead of chains of fetch/filter steps or copy-pasted
                per-id "slot" steps.
            enabled: False disables the workflow — every trigger and every manual
                start is refused until it is set back to True. Omit to keep current.
            use_storage: Turn this workflow's private key/value storage on or off.
                Omit to keep current. A `storage` step in a workflow that has it
                off fails loudly rather than quietly not persisting.
            use_meta_llm: Turn the meta-LLM on or off. Omit to keep current.
            fail_on_quota: True: a runtime out of quota fails the run. False:
                the run waits in the runtime's queue until the quota is back.
                Omit to keep current.
            brain_access: Shared company memory ceiling ("none" | "read" |
                "write") for the agent steps. Omit to keep current.
            brain_write_prefixes: Extra gbrain slug prefixes this workflow's
                agents may write under besides the carrier namespace, as a list
                or comma-separated string (e.g. "kb/initiatives/"). Only
                prefixes in the operator allowlist GBRAIN_WRITE_PREFIXES_ALLOWED
                take effect; needs brain_access "write". Omit to keep current; [] or "" clears.
            relayout: Recompute every canvas position from the graph. Off by
                default, because a stored position may be where a person dragged
                the node on the canvas and replacing their arrangement is not an
                improvement -- new steps are placed automatically either way.
                Pass True when the rewiring was large enough that the old
                arrangement no longer describes the graph.
            on_finish_json: JSON array of clean-up steps that run once when a
                run ends (completed, failed, cancelled or rejected), also when the
                graph halted because a step failed. Types: github, sentry, slack,
                http_call, pubsub_publish, python, storage. Each may carry `when`
                (a condition over the final state plus run_status, run_error,
                failed_step, run_id). Ids must differ from the step ids. Replaces the stored
                ones; omit to keep them, "[]" removes them.

        """
        # Annotated `str`, not `str | None`, to stay identical to the MCP tool
        # of the same name (the surfaces are asserted to match): FastMCP
        # pre-parses a JSON string argument unless the annotation is exactly
        # `str`, which makes a `str | None` JSON field impossible to set.
        # Empty string means "omitted".
        return await core.update_workflow(
            deps, workflow_id, name, description, steps_json or None, enabled,
            use_storage, use_meta_llm, relayout=relayout, brain_access=brain_access,
            brain_write_prefixes=brain_write_prefixes, fail_on_quota=fail_on_quota,
            on_finish_json=on_finish_json or None,
        )

    @tool
    async def delete_workflow(workflow_id: str) -> str:
        """Permanently delete a workflow definition.

        Args:
            workflow_id: The workflow ID to delete.
        """
        return await core.delete_workflow(deps, workflow_id)

    # --- Agent tools ---

    @tool
    async def list_agents() -> str:
        """List all available agent definitions."""
        return await core.list_agents(deps)

    @tool
    async def get_agent(agent_id: str) -> str:
        """Get full agent definition by id or name."""
        return await core.get_agent(deps, agent_id)

    @tool
    async def create_agent(agent_id: str, name: str, description: str = "", default_runtime: str = "local", agent_input_json: str = "{}", protocol: str = "http-poll", acp_agent: str = None, brain_access: str = "none", max_concurrency: int = None, runner_id: str = None, pool_id: str = None) -> str:
        """Create a new agent definition. agent_input_json is a JSON object of default input overrides.

        protocol: "http-poll" (pi-cloud-agent /start + /poll, the default) or
        "acp" (ACP over WebSocket through acp-web-proxy). acp_agent names the
        agent in the proxy's config (e.g. pi, claude, codex); empty = proxy default.
        brain_access: shared company memory (gbrain) clearance, "none" (default),
        "read" or "write"; a workflow step gets the lower of this and the
        workflow's brain_access.
        max_concurrency: most runs of this agent's runtime executing at once,
        across all workflows and users (more runs queue); omit or 0 = no limit.
        runner_id: with default_runtime "runner", the connected machine
        (Runners panel, e.g. "rnr-..."); protocol becomes "acp" and acp_agent
        must be one the runner offers.
        pool_id: with default_runtime "pool", the runtime pool (list_runtime_pools)
        whose members run this agent: each workflow run takes the next online
        member and keeps it for all its steps. protocol becomes "acp"; the
        member decides the machine and its ACP agent.
        """
        return await core.create_agent(
            deps, agent_id, name, description, default_runtime, agent_input_json, protocol, acp_agent,
            brain_access, max_concurrency, runner_id, pool_id,
        )

    @tool
    async def update_agent(agent_id: str, name: str = None, description: str = None, default_runtime: str = None, agent_input_json: str = None, protocol: str = None, acp_agent: str = None, addons_json: str = None, brain_access: str = None, max_concurrency: int = None, runner_id: str = None, pool_id: str = None) -> str:
        """Update an existing agent definition. Only provided fields are changed; others preserved.

        protocol: "http-poll" or "acp". acp_agent: the proxy's agent name for
        ACP agents (pi, claude, codex); "" resets it to the proxy default.
        addons_json: the agent's full addon list (replaces it; "[]" clears),
        read the current one with get_agent first. Types: s3 {bucket, path --
        "{workflow_id}" is the run id; the run's workspace archive lives at
        <path>/workspace.tar.gz}, mcp {servers: {name: bool | access level
        {preset, tools: [globs], permissions: {github_permission: read|write},
        git_read}}}, tools {tools: {name: bool}}, datasource {source_id,
        allowed_operations}.
        brain_access: shared company memory clearance ("none" | "read" |
        "write"); omit to keep current.
        max_concurrency: most runs of this agent's runtime executing at once,
        across all workflows and users (more runs queue); 0 = no limit, omit
        to keep current.
        runner_id: the connected machine for default_runtime "runner"
        ("" clears it); omit to keep current.
        pool_id: the runtime pool for default_runtime "pool" ("" clears it);
        omit to keep current.
        """
        return await core.update_agent(
            deps, agent_id, name, description, default_runtime, agent_input_json, protocol, acp_agent,
            addons_json, brain_access, max_concurrency, runner_id, pool_id,
        )

    @tool
    async def list_agent_concurrency(key: str = None) -> str:
        """Who runs and who queues on each concurrency-limited agent runtime.

        A runtime key is "runner:<runner_id>:<acp_agent>" (an agent on a
        connected machine) or "agent:<agent_id>". Returns JSON: per key its
        limit, holders and FIFO queue (runs of workflows you cannot see are
        counted but hidden). key: only that runtime.
        """
        return await core.list_agent_concurrency(deps, key)

    @tool
    async def update_runner_concurrency(runner_id: str, agent: str, max_concurrency: int) -> str:
        """Cap how many runs of one agent on a connected machine (runner) execute at once.

        Applies across all workflows and users; more runs queue. agent: the
        agent's name on the machine (e.g. claude, codex). max_concurrency: 0
        removes the cap.
        """
        return await core.update_runner_concurrency(deps, runner_id, agent, max_concurrency)

    @tool
    async def list_definition_repos() -> str:
        """Git repositories carrier syncs agents, workflows, pools and runners from (super admins).

        Returns JSON per repository: url, ref, path, mode (read_only |
        read_write), visibility, trusted, enabled and the last sync status
        (state, commit, counts, problems).
        """
        return await core.list_definition_repos(deps)

    @tool
    async def get_definition_repo(repo_id: str) -> str:
        """One definition repository with its full status and pre-authorised runners (super admins)."""
        return await core.get_definition_repo(deps, repo_id)

    @tool
    async def create_definition_repo(
        repo_id: str, url: str, name: str = "", ref: str = "main", path: str = "", mode: str = "read_only",
        visibility: str = "public", team_id: str = "", trusted: bool = False, prune: bool = True,
        enabled: bool = True, poll_interval_s: int = 300,
    ) -> str:
        """Connect a git repository of agents/workflows/pools/runners and sync it (super admins).

        repo_id: slug (a-z, 0-9, '-'). url: https://… or ssh://… / git@host:path.
        path: folder inside the repository holding agents/, workflows/,
        pools/, runners/. mode: read_only, or read_write (edits in carrier
        are committed and pushed). visibility: public | team (team_id) |
        private — every item gets it. trusted: allow executable content
        (python/execute steps, docker/k8s agents, brain access) and runners.
        This tool takes no credentials: a private repository needs its token
        or SSH key set in Administration → Repositories.
        """
        return await core.create_definition_repo(
            deps, repo_id, url, name, ref, path, mode, visibility, team_id, trusted, prune, enabled,
            poll_interval_s,
        )

    @tool
    async def update_definition_repo(
        repo_id: str, name: str | None = None, url: str | None = None, ref: str | None = None,
        path: str | None = None, mode: str | None = None, visibility: str | None = None,
        team_id: str | None = None, trusted: bool | None = None, prune: bool | None = None,
        enabled: bool | None = None, poll_interval_s: int | None = None,
    ) -> str:
        """Change a definition repository's settings (omitted ones stay) and sync it (super admins).
        Credentials are kept as stored; change them in the UI."""
        return await core.update_definition_repo(
            deps, repo_id, name, url, ref, path, mode, visibility, team_id, trusted, prune, enabled,
            poll_interval_s,
        )

    @tool
    async def delete_definition_repo(repo_id: str, keep_items: bool = False) -> str:
        """Remove a definition repository (super admins). Its items are deleted and its runners
        revoked, or with keep_items=true detached and kept as ordinary items."""
        return await core.delete_definition_repo(deps, repo_id, keep_items)

    @tool
    async def sync_definition_repo(repo_id: str) -> str:
        """Fetch a definition repository now and apply it; returns the sync status (super admins)."""
        return await core.sync_definition_repo(deps, repo_id)

    @tool
    async def list_runner_versions() -> str:
        """acp-web-proxy versions of the connected machines (runners).

        Returns JSON: the default release, the release watcher (auto_update:
        enabled, last_check with its result: applied, current, soaking,
        skipped, no_release or error), and per runner its auto_update flag,
        its version and
        commit, its target release (its own or the default), whether it is up
        to date, what the machine allows (updates.mode carrier|off, source,
        supervised) and the state of the last update (requested, accepted,
        waiting, installing, restarting, done, failed, refused, unsupported).
        """
        return await core.list_runner_versions(deps)

    @tool
    async def set_runner_proxy_version(ref: str = "", sha: str = "", runner_id: str = "", clear: bool = False) -> str:
        """Set the acp-web-proxy release runners should run; connected ones are asked to update at once.

        ref: a release tag (vX.Y.Z; branches are refused). sha: the commit
        the tag names (looked up on GitHub when empty). runner_id: only that
        runner (its owner or an admin); empty: the default for every runner
        without its own target (admin). clear=true removes the target. Each
        machine still decides: it updates only if its own config allows it,
        waits until its agents are idle, and rolls back if the new version
        does not connect. Follow progress with list_runner_versions.
        """
        return await core.set_runner_proxy_version(deps, ref, sha, runner_id, clear)

    @tool
    async def set_runner_auto_update(runner_id: str, enabled: bool = True) -> str:
        """Turn proxy auto-update on or off for one runner (its owner or an admin).

        On (the default for every runner): the runner follows the default
        acp-web-proxy release, which carrier moves to each new release it
        finds on GitHub, and is asked to update now if it is behind. Off: the
        runner keeps its version unless given a release of its own with
        set_runner_proxy_version.
        """
        return await core.set_runner_auto_update(deps, runner_id, enabled)

    @tool
    async def retry_runner_update(runner_id: str) -> str:
        """Ask a runner again to move to its target acp-web-proxy release (after a failure or refusal)."""
        return await core.retry_runner_update(deps, runner_id)

    @tool
    async def delete_agent(agent_id: str) -> str:
        """Delete an agent definition by exact id."""
        return await core.delete_agent(deps, agent_id)

    # ── runtime pools ───────────────────────────────────────────────────────

    @tool
    async def list_runtime_pools() -> str:
        """List runtime pools you can see: members, how many are online now, and which runs hold which member.

        A runtime pool is a set of runner agents (agents on connected
        machines, private ones included) that pool agents (default_runtime
        "pool") run on. Each workflow run takes the next online member (round
        robin) and keeps it for all its steps; it moves on only when that
        member goes offline.
        """
        return await core.list_runtime_pools(deps)

    @tool
    async def get_runtime_pool(pool_id: str) -> str:
        """One runtime pool: members, online status, quota limits and the runs holding each member."""
        return await core.get_runtime_pool(deps, pool_id)

    @tool
    async def create_runtime_pool(
        pool_id: str, name: str, description: str = "", visibility: str = None, team_id: str = None,
    ) -> str:
        """Create a runtime pool. visibility: private (default), team or public; team_id with
        "team" (default: your team). Members are added by their owners with join_runtime_pool."""
        return await core.create_runtime_pool(deps, pool_id, name, description, visibility, team_id)

    @tool
    async def update_runtime_pool(
        pool_id: str, name: str = None, description: str = None, visibility: str = None, team_id: str = None,
    ) -> str:
        """Rename a runtime pool or change who can see it. Members change only through join/leave."""
        return await core.update_runtime_pool(deps, pool_id, name, description, visibility, team_id)

    @tool
    async def delete_runtime_pool(pool_id: str) -> str:
        """Delete a runtime pool no agent uses any more."""
        return await core.delete_runtime_pool(deps, pool_id)

    @tool
    async def join_runtime_pool(pool_id: str, agent_id: str) -> str:
        """Add YOUR OWN runner agent to a runtime pool.

        Only the agent's owner may do this: workflows using the pool will run
        on that agent's machine, with whatever it can reach. Private agents
        may join; they stay private (nobody else can see or edit them).
        """
        return await core.join_runtime_pool(deps, pool_id, agent_id)

    @tool
    async def leave_runtime_pool(pool_id: str, agent_id: str) -> str:
        """Take an agent out of a runtime pool (its owner, whoever may edit the pool, or the pool team's admins)."""
        return await core.leave_runtime_pool(deps, pool_id, agent_id)

    # --- Data source tools ---

    @tool
    async def list_datasources() -> str:
        """List all registered data sources with their operations."""
        return await core.list_datasources(deps)

    @tool
    async def get_datasource(source_id: str) -> str:
        """Read one data source in full: auth type and every operation's shape.

        Read this before calling update_datasource: that tool replaces the whole
        operation list, so without the current definition an update silently
        drops the operations it does not mention. Secrets are never returned.

        Args:
            source_id: The data source id or name.
        """
        return await core.get_datasource(deps, source_id)

    @tool
    async def list_scripts() -> str:
        """List the Python scripts in the library that `python` steps reference."""
        return await core.list_scripts(deps)

    @tool
    async def get_script(script_id: str, include_code: bool = True) -> str:
        """Read one script from the library.

        Args:
            script_id: The script id or name.
            include_code: False for metadata only, when the body is long.
        """
        return await core.get_script(deps, script_id, include_code)

    @tool
    async def create_script(
        script_id: str, name: str, code: str, description: str = ""
    ) -> str:
        """Add a Python script to the library for `python` steps to reference.

        Args:
            script_id: Unique kebab-case identifier (e.g. "deadline-compute").
            name: Human-readable display name, unique in the library.
            code: The script body. Runs with a `state` dict in scope and must set
                `output`. It cannot import project modules, so it must be
                self-contained; only the sandbox's allowed stdlib is available.
            description: What the script does.
        """
        return await core.create_script(deps, script_id, name, code, description)

    @tool
    async def update_script(
        script_id: str,
        name: str | None = None,
        code: str | None = None,
        description: str | None = None,
    ) -> str:
        """Change a library script; omitted fields keep their stored value.

        Args:
            script_id: The script id or name.
            name: New display name (omit to keep current).
            code: New body (omit to keep current).
            description: New description (omit to keep current).
        """
        return await core.update_script(deps, script_id, name, code, description)

    @tool
    async def delete_script(script_id: str) -> str:
        """Remove a script from the library.

        Refused while a workflow step still references it.

        Args:
            script_id: The script id or name.
        """
        return await core.delete_script(deps, script_id)

    @tool
    async def create_datasource(
        source_id: str,
        name: str,
        base_url: str,
        operations_json: str,
        description: str = "",
        kind: str = "http",
        auth_json: str = "",
    ) -> str:
        """Create a data source definition and publish its MCP tools.

        Args:
            source_id: Unique kebab-case identifier (e.g. "github-api").
            name: Human-readable display name.
            base_url: Base URL of the API (GraphQL sources POST to it directly).
            operations_json: JSON array of operation objects. Each needs "name" plus
                "path" (http) or "query" (graphql), and optionally "method",
                "params" ([{name, type, required, description}]), "mapping"
                (JMESPath), "paginate", "response_schema". Templates may use
                {params.x} and {other_operation.field.path}.
            description: What this data source provides.
            kind: "http" or "graphql".
            auth_json: Optional JSON auth block carrying the secret value itself,
                e.g. {"type": "bearer", "token": "<token>"},
                {"type": "basic", "username": "...", "password": "..."} or
                {"type": "header", "header_name": "X-Api-Key", "value": "..."} or
                {"type": "query", "param_name": "key", "value": "..."} for an
                API that takes its key only in the query string (Google
                Static Maps: ?key=); the value is redacted from logged and
                raised URLs.
                {"type": "google", "scopes": [...]} carries no secret — the
                backend impersonates its configured Google service account.
                Better than pasting a secret: replace the secret field with
                "from_config" naming a backend credential env var, e.g.
                {"type": "basic", "username": "svc@example.com",
                 "from_config": "JIRA_API_TOKEN"} — the backend substitutes the
                value, so the secret never passes through this call.
                With DATASOURCE_SECRET_STORAGE=protected, "secret_ref" names a
                Secret Manager secret instead ("<secret>[#prop][@version]"),
                e.g. {"type": "query", "param_name": "key",
                 "secret_ref": "my-maps-api-key"}; either reference must be
                bound to the base_url host in SECRET_HOST_BINDINGS.
                A non-JSON response (image/png, application/pdf, ...) is
                returned as one record {"__binary__": true, "content_type",
                "bytes", "sha256", "data_base64"}; an agent calling the tool
                gets an image as image content.
                For Google Sheets use create_google_sheets_datasource instead,
                which brings the operations with it.
        """
        return await core.create_datasource(
            deps, source_id, name, base_url, operations_json, description, kind, auth_json
        )

    @tool
    async def update_datasource(
        source_id: str,
        name: str | None = None,
        description: str | None = None,
        base_url: str | None = None,
        operations_json: str = "",
        auth_json: str = "",
        pubsub_json: str = "",
    ) -> str:
        """Update a data source definition. Only provided fields change.

        Args:
            source_id: The data source id or name.
            name: New display name (omit to keep current).
            description: New description (omit to keep current).
            base_url: New base URL (omit to keep current).
            operations_json: JSON array replacing ALL operations (omit to keep current).
            auth_json: JSON auth block replacing the current one (omit to keep
                current). Same shape as create_datasource's, "from_config"
                included — that is how a credential is rotated without the new
                value passing through this call.
            pubsub_json: For kind="pubsub" sources — JSON object
                {topic, subscription, project_id, event_schema} replacing the
                current Pub/Sub block (omit to keep current).
        """
        # Annotated `str`, not `str | None`, to stay identical to the MCP tool
        # of the same name (the surfaces are asserted to match): FastMCP
        # pre-parses a JSON string argument unless the annotation is exactly
        # `str`, which makes a `str | None` JSON field impossible to set.
        # Empty string means "omitted".
        return await core.update_datasource(
            deps, source_id, name, description, base_url,
            operations_json or None, auth_json or None, pubsub_json or None,
        )

    @tool
    async def resolve_google_file(ref: str) -> str:
        """Check whether the backend can reach a Google Drive document.

        Call this before creating or using a Google Sheets data source: access
        is granted per document by sharing it with the backend's service
        account, so a URL a person can open is not necessarily one the backend
        can read. Reports the file id, name, type and whether writes will work,
        or which address the document has to be shared with.

        Args:
            ref: The document's URL as copied from the browser, or its bare
                file id.
        """
        return await core.resolve_google_file(deps, ref)

    @tool
    async def create_google_sheets_datasource(
        source_id: str = "google-sheets",
        name: str = "Google Sheets",
        description: str = "",
    ) -> str:
        """Create the Google Sheets data source with its Sheets v4 operations.

        Reads (get_metadata, get_values, batch_get_values) plus writes
        (update_values, batch_update_values, append_values). The writes are
        gated behind approval, and values are written as RAW text rather than
        formulas. Every spreadsheet must be shared with the backend's service
        account first — check with resolve_google_file.

        Args:
            source_id: Identifier to store it under (default "google-sheets").
            name: Display name.
            description: What this source is for; empty uses a default that
                names the address spreadsheets must be shared with.
        """
        return await core.create_google_sheets_datasource(
            deps, source_id, name, description
        )

    @tool
    async def probe_google_sheet(
        file_id: str,
        sheet: str = "",
        header_row: int = 1,
        source_id: str = "google-sheets",
    ) -> str:
        """Read a spreadsheet's tabs, header row, sample rows and fingerprint.

        Call this before authoring a binding, and use its output verbatim: a
        binding may only name columns that appear in the headers it returns,
        and the fingerprint it reports has to be stored with the binding so a
        later change to the header row is detected instead of silently writing
        to the wrong column.

        Args:
            file_id: Spreadsheet file id (resolve_google_file returns it).
            sheet: Tab title; empty means the first tab.
            header_row: 1-based row the column names are on (default 1).
            source_id: The Google Sheets data source to probe through.
        """
        return await core.probe_google_sheet(
            deps, file_id, sheet, header_row, source_id
        )

    @tool
    async def list_sheet_bindings(source_id: str = "google-sheets") -> str:
        """List the declarative sheet bindings on a data source.

        Each binding compiles into an operation of the same name, so anything
        listed here is callable as `operation: <binding name>` from a workflow
        `data_source` step or as its own MCP tool.

        Args:
            source_id: The data source id or name.
        """
        return await core.list_sheet_bindings(deps, source_id)

    @tool
    async def get_sheet_binding(name: str, source_id: str = "google-sheets") -> str:
        """Read one binding back as the JSON save_sheet_binding accepts.

        Args:
            name: The binding name.
            source_id: The data source id or name.
        """
        return await core.get_sheet_binding(deps, name, source_id)

    @tool
    async def save_sheet_binding(
        binding_json: str,
        source_id: str = "google-sheets",
    ) -> str:
        """Create or replace a declarative Google Sheets binding.

        A binding says what to read or write and where, as data — no code and
        no prose. Saving one compiles it into an operation of the same name on
        the same data source, which is what makes it callable from a workflow
        step, /try-operation and the datasources MCP tools.

        Probe the sheet first (probe_google_sheet): every column name here must
        appear in that sheet's header row, and `schema.fingerprint` must be the
        one the probe reported, or the binding is refused.

        Shape (read):
          {"version": 1, "name": "read_open_projects",
           "document": {"provider": "google_sheets", "file_id": "...",
                        "name": "...", "sheet": "Projects", "sheet_id": 123},
           "schema": {"header_row": 1, "headers": ["project_id", "status"],
                      "fingerprint": "sha256:..."},
           "operation": "read",
           "read": {"mode": "rows", "columns": ["project_id", "status"],
                    "filter": {"op": "and", "clauses": [
                        {"column": "status", "op": "eq",
                         "value": {"literal": "open"}}]},
                    "limit": 200},
           "output": {"key": "projects"}}

        Shape (write):
          {..., "operation": "write",
           "write": {"mode": "update_by_key", "key_column": "project_id",
                     "key_value": {"from": "state.project.id"},
                     "on_missing": "error", "value_input_option": "RAW",
                     "blank_policy": "skip",
                     "columns": {"status": {"from": "state.classification"},
                                 "notes": {"literal": "Reviewed"}}}}

        Read modes: rows (columns required, optional filter, optional limit),
        row_by_key (key_column + key_value + columns, on_missing null|error),
        cells (range as {"a1": "Projects!D7"} or {"named_range": "total"}).
        Write modes: update_by_key (on_missing error|append|skip), append_row,
        set_cells. Filter operators: eq ne lt lte gt gte in contains.

        Two rules worth stating plainly:
        - write.columns is a map, and a column left out of it is NEVER
          touched. That is what makes a write safe next to a human editor.
          Do not list a column just to keep its current value.
        - value_input_option defaults to RAW, which stores every value as
          inert text. USER_ENTERED makes a value beginning with "=" a live
          formula; values from workflow state are not trusted text, so a
          leading =, +, - or @ is prefixed with an apostrophe unless the
          binding also sets "allow_formulas": true.

        Every {"from": "state.<path>"} becomes a declared param of the
        compiled operation, named after the path, which the caller supplies.

        Args:
            binding_json: The binding as a JSON object (shapes above).
            source_id: The Google Sheets data source to save it on.
        """
        return await core.save_sheet_binding(deps, binding_json, source_id)

    @tool
    async def delete_sheet_binding(name: str, source_id: str = "google-sheets") -> str:
        """Delete a sheet binding and the operation it compiled to.

        Args:
            name: The binding name.
            source_id: The data source id or name.
        """
        return await core.delete_sheet_binding(deps, name, source_id)

    @tool
    async def preview_sheet_binding(
        name: str,
        state_json: str = "",
        source_id: str = "google-sheets",
    ) -> str:
        """Dry-run a binding against sample state; nothing is written.

        For a write this reads the sheet, resolves the target row, checks the
        header fingerprint and composes the write, then reports each cell with
        its before and after value. Use it to confirm a binding lands on the
        cells you intended before a workflow calls it for real.

        Args:
            name: The binding name.
            state_json: JSON object standing in for workflow state, e.g.
                {"project": {"id": "P-1"}} for a binding referencing
                state.project.id.
            source_id: The data source id or name.
        """
        return await core.preview_sheet_binding(
            deps, name, state_json, source_id
        )

    @tool
    async def compile_sheet_binding_code(
        name: str,
        instruction: str = "",
        answers_json: str = "",
        force: bool = False,
        source_id: str = "google-sheets",
    ) -> str:
        """Generate the computation of a binding a declarative form cannot express.

        Tier 1 (save_sheet_binding) covers reading rows, reading a row by key and
        setting named columns. It cannot express computation across rows --
        grouping, aggregation, arithmetic. This generates just that part: a small
        Python function turning the sheet's records into values, while the binding
        keeps declaring the document, the tab, the key column and the columns that
        may be written. Generated code produces values, never addresses, and cannot
        touch a column the binding does not list.

        Save the binding first with save_sheet_binding, including the column map a
        write may set; this fills in its computation.

        Three outcomes: clarifying questions (nothing stored -- answer them and call
        again with answers_json), a successful compile (code stored switched OFF;
        read it with get_sheet_binding_code, then activate it), or failure after
        several attempts with the checker's own rejection.

        Requires admin permission: it stores code this backend later executes.

        Args:
            name: Binding to generate the computation for.
            instruction: What to compute, in plain language. Omit to re-use the
                instruction stored on the binding, which is what a recompile means.
            answers_json: JSON object of {"<question>": "<answer>"} answering a
                previous call's questions.
            force: Re-run the model even when nothing about the request changed.
            source_id: The data source id or name.
        """
        return await core.compile_sheet_binding_code(
            deps, name, instruction, answers_json, force, source_id
        )

    @tool
    async def get_sheet_binding_code(
        name: str,
        source_id: str = "google-sheets",
    ) -> str:
        """Read a binding's generated code, with its verification state.

        Use this before activating a binding, and whenever one behaves oddly: it
        reports the code, the model and instruction it came from, whether it is
        activated or stale, whether a person has edited it, and when its frozen
        test last reproduced.

        Args:
            name: Binding to read the code of.
            source_id: The data source id or name.
        """
        return await core.get_sheet_binding_code(deps, name, source_id)

    @tool
    async def edit_sheet_binding_code(
        name: str,
        code: str,
        source_id: str = "google-sheets",
    ) -> str:
        """Replace a binding's generated code with a hand-written version.

        Held to exactly the checks the generated version was: the same allow-list on
        what the code may contain, the same sandbox, the same run-it-twice
        determinism check, and the same rule that a write may only produce values
        for the columns the binding lists.

        This permanently stops regeneration for this binding -- a later compile
        refuses rather than overwriting the edit -- and switches the binding off
        again, because this is new code and the previous approval was of the
        previous code.

        Requires admin permission: it stores code this backend later executes.

        Args:
            name: Binding whose code to replace.
            code: Full replacement source, defining transform(records, params).
            source_id: The data source id or name.
        """
        return await core.edit_sheet_binding_code(deps, name, code, source_id)

    @tool
    async def activate_sheet_binding_code(
        name: str,
        source_id: str = "google-sheets",
    ) -> str:
        """Switch a compiled transform on, re-proving it against its frozen test.

        Compiling and activating are separate events on purpose: the first says the
        code passed its checks, the second says somebody read the code and its
        output and accepted it. Read get_sheet_binding_code first.

        Requires admin permission: it puts generated code into service.

        Args:
            name: Binding to activate.
            source_id: The data source id or name.
        """
        return await core.activate_sheet_binding_code(deps, name, source_id)

    @tool
    async def retest_sheet_binding_code(
        name: str,
        source_id: str = "google-sheets",
    ) -> str:
        """Re-run a binding's frozen test and re-check the sheet's header row.

        Two independent questions: does the code still compute the answer it was
        approved for, and does the sheet still have the header row it was written
        against. Either failing marks the binding stale and switches it off, which
        is a change to it -- hence a write, not a read.

        Args:
            name: Binding to re-test.
            source_id: The data source id or name.
        """
        return await core.retest_sheet_binding_code(deps, name, source_id)

    @tool
    async def mark_sheet_binding_stale(
        name: str,
        reason: str = "",
        source_id: str = "google-sheets",
    ) -> str:
        """Switch a binding's generated code off until somebody re-confirms it.

        Use this the moment a generated binding looks wrong. It stops running
        immediately; re-testing and activating it again are what bring it back. No
        admin permission is needed -- stopping something suspicious should never be
        the privileged direction.

        Args:
            name: Binding to mark stale.
            reason: Why, recorded on the binding and shown in the editor.
            source_id: The data source id or name.
        """
        return await core.mark_sheet_binding_stale(deps, name, reason, source_id)

    @tool
    async def create_pubsub_datasource(
        source_id: str,
        name: str,
        topic: str,
        event_schema_json: str = "",
        subscription: str = "",
        project_id: str = "",
        description: str = "",
    ) -> str:
        """Deprecated — use create_event. Registers the topic as an event.

        Args:
            source_id: Unique kebab-case identifier (e.g. "orders-events").
            name: Human-readable display name.
            topic: Topic short name ("orders") or full path
                ("projects/<project>/topics/orders").
            event_schema_json: Optional JSON object describing the message payload —
                same shape as an operation response_schema ({"type": "object",
                "required": [...], "properties": {...}}). Events that do not
                match it never start a run.
            subscription: Existing subscription to pull from. Leave empty to have
                one created on first use and saved back onto this event.
            project_id: Project override; empty uses the backend's PUBSUB_PROJECT_ID.
            description: What this topic carries.
        """
        return await core.create_pubsub_datasource(
            deps, source_id, name, topic, event_schema_json, subscription, project_id,
            description,
        )

    @tool
    async def list_events() -> str:
        """List the events (Pub/Sub topics) workflows can be triggered by."""
        return await core.list_events(deps)

    @tool
    async def get_event(event_id: str) -> str:
        """Read one event in full, including its payload schema.

        list_events omits the schema, so this is the only way to see what an
        event validates incoming messages against — and a message that fails
        that schema never starts a run.

        Args:
            event_id: The event id or name.
        """
        return await core.get_event(deps, event_id)

    @tool
    async def create_event(
        event_id: str,
        name: str,
        topic: str,
        event_schema_json: str = "",
        subscription: str = "",
        project_id: str = "",
        description: str = "",
    ) -> str:
        """Register a Pub/Sub topic as a reusable event for triggers.

        A `pubsub` trigger step can then say `event: <event_id>` instead of
        repeating the topic, event schema and subscription in every workflow.

        Args:
            event_id: Unique kebab-case identifier (e.g. "orders-events").
            name: Human-readable display name. Refused when another event
                already uses it — rename, or update that event instead.
            topic: Topic short name ("orders") or full path
                ("projects/<project>/topics/orders").
            event_schema_json: Optional JSON object describing the message payload —
                same shape as an operation response_schema ({"type": "object",
                "required": [...], "properties": {...}}). Events that do not
                match it never start a run.
            subscription: Existing subscription to pull from. Leave empty to have
                one created on first use and saved back onto this event.
            project_id: Project override; empty uses the backend's PUBSUB_PROJECT_ID.
            description: What this topic carries.
        """
        return await core.create_event(
            deps, event_id, name, topic, event_schema_json, subscription, project_id,
            description,
        )

    @tool
    async def update_event(
        event_id: str,
        name: str | None = None,
        description: str | None = None,
        topic: str | None = None,
        subscription: str | None = None,
        project_id: str | None = None,
        event_schema_json: str = "",
    ) -> str:
        """Change an existing event; omitted fields keep their stored value.

        Args:
            event_id: The event id or name.
            name: New display name (omit to keep current).
            description: New description (omit to keep current).
            topic: New topic (omit to keep current).
            subscription: New subscription to pull from (omit to keep current).
            project_id: New project override (omit to keep current).
            event_schema_json: JSON object replacing the event schema (omit to
                keep current).
        """
        # Annotated `str`, not `str | None`, to stay identical to the MCP tool
        # of the same name (the surfaces are asserted to match): FastMCP
        # pre-parses a JSON string argument unless the annotation is exactly
        # `str`, which makes a `str | None` JSON field impossible to set.
        # Empty string means "omitted".
        return await core.update_event(
            deps, event_id, name, description, topic, subscription, project_id,
            event_schema_json or None,
        )

    @tool
    async def delete_event(event_id: str) -> str:
        """Permanently delete an event.

        Workflow steps still pointing at it stop resolving, so check
        list_workflows first.

        Args:
            event_id: The event id or name.
        """
        return await core.delete_event(deps, event_id)

    @tool
    async def list_pubsub_subscriptions() -> str:
        """List which workflow steps are subscribed to Pub/Sub, and to what."""
        return core.list_pubsub_subscriptions(deps)

    # --- Data source schema import ---
    #
    # Specifications are parsed by code, never re-typed by the model: the tools
    # below hand back operation *names*, and the create/extend tools copy the
    # parsed operation objects verbatim. That keeps a 500-endpoint OpenAPI
    # document out of the context window and out of the failure modes of
    # transcribing JSON.

    @tool
    async def import_datasource_schema(
        schema_url: str, kind: str = "http", auth_json: str = ""
    ) -> str:
        """List the operations an API specification defines. Stores nothing.

        Use this before creating a data source for an API that publishes a
        specification — it is the only way to get exact paths, params and
        response schemas without guessing.

        Args:
            schema_url: URL of an OpenAPI/Swagger document (JSON or YAML), a
                GraphQL introspection result, GraphQL SDL — or, with
                kind="graphql", the GraphQL endpoint itself (it is introspected).
            kind: "http" or "graphql".
            auth_json: Optional auth block if the schema URL needs credentials,
                same shape as create_datasource's auth_json.

        Returns:
            The declared base URL plus one line per operation. Pass the names you
            want to create_datasource_from_schema or
            add_datasource_operations_from_schema — the parsed operations are
            copied as-is, so never re-type them yourself.
        """
        return await core.import_datasource_schema(deps, schema_url, kind, auth_json)

    @tool
    async def create_datasource_from_schema(
        source_id: str,
        name: str,
        schema_url: str,
        operation_names: str,
        base_url: str = "",
        description: str = "",
        kind: str = "http",
        auth_json: str = "",
    ) -> str:
        """Create a data source from a specification, keeping only the named operations.

        Args:
            source_id: Unique kebab-case identifier (e.g. "github-api").
            name: Human-readable display name.
            schema_url: Same as import_datasource_schema.
            operation_names: Comma-separated operation names from
                import_datasource_schema's output.
            base_url: Base URL for the calls; defaults to the one the
                specification declares.
            description: What this data source provides.
            kind: "http" or "graphql".
            auth_json: Auth block for the API calls (also used to fetch the schema).
        """
        return await core.create_datasource_from_schema(
            deps, source_id, name, schema_url, operation_names, base_url,
            description, kind, auth_json,
        )

    @tool
    async def add_datasource_operations_from_schema(
        source_id: str,
        schema_url: str,
        operation_names: str,
        kind: str = "http",
        auth_json: str = "",
    ) -> str:
        """Add operations from a specification to an existing data source.

        Existing operations are kept; a name that already exists is skipped
        rather than overwritten.

        Args:
            source_id: The data source id or name.
            schema_url: Same as import_datasource_schema.
            operation_names: Comma-separated operation names to add.
            kind: "http" or "graphql".
            auth_json: Optional auth block if the schema URL needs credentials.
        """
        return await core.add_datasource_operations_from_schema(
            deps, source_id, schema_url, operation_names, kind, auth_json
        )

    @tool
    async def delete_datasource(source_id: str) -> str:
        """Permanently delete a data source definition and unpublish its tools.

        Args:
            source_id: The data source id or name.
        """
        return await core.delete_datasource(deps, source_id)

    # ── messaging ───────────────────────────────────────────────────────────
    #
    # Same provider abstraction as the `slack` workflow step, so an operator
    # posting from here and a workflow step posting from a run share one
    # implementation.  No tool takes a credential: providers read theirs from
    # settings.

    @tool
    async def post_message(channel: str, text: str, thread_id: str = "", provider: str = "slack") -> str:
        """Post a message to a chat channel.

        Call read_messages first when you need the channel's recent context.
        The provider's credential comes from this deployment's settings, so
        there is no token to pass and none is accepted.

        Args:
            channel: Channel id to post into (e.g. a Slack channel id).
            text: Message body. The slack provider renders Slack mrkdwn.
            thread_id: Post as a reply inside this thread instead of as a new
                top-level message.
            provider: Messaging provider name (default "slack").
        """
        return await core.post_message(deps, channel, text, thread_id, provider)

    @tool
    async def read_messages(channel: str, limit: int = 20, oldest: str = "", provider: str = "slack") -> str:
        """Read a chat channel's recent messages, newest first.

        Args:
            channel: Channel id to read.
            limit: Maximum number of messages to return (default 20).
            oldest: Only messages at or after this provider timestamp.
            provider: Messaging provider name (default "slack").
        """
        return await core.read_messages(deps, channel, limit, oldest, provider)

    @tool
    async def read_thread(channel: str, thread_id: str, provider: str = "slack") -> str:
        """Read every message in one chat thread, the root message first.

        Use this before replying to check whether the reply is already there,
        so a re-run does not post it twice.

        Args:
            channel: Channel id the thread lives in.
            thread_id: Id of the thread's root message.
            provider: Messaging provider name (default "slack").
        """
        return await core.read_thread(deps, channel, thread_id, provider)

    @tool
    async def send_direct_message(user_id: str, text: str, provider: str = "slack") -> str:
        """Send a direct message to one user.

        Opens (or reuses) the DM channel and posts there, so nothing reaches a
        shared channel. This is the path for an alert that must not be
        broadcast — a false all-clear in a shared channel is worse than a DM
        nobody expected.

        Args:
            user_id: The provider's user id to send the DM to.
            text: Message body.
            provider: Messaging provider name (default "slack").
        """
        return await core.send_direct_message(deps, user_id, text, provider)

    @tool
    async def delete_message(channel: str, message_id: str, provider: str = "slack") -> str:
        """Permanently delete a message this platform posted.

        Irreversible, and only works for messages the platform's own bot
        created.

        Args:
            channel: Channel id the message is in.
            message_id: Id of the message to delete.
            provider: Messaging provider name (default "slack").
        """
        return await core.delete_message(deps, channel, message_id, provider)

    # --- Teams, users and visibility ---

    @tool
    async def who_am_i() -> str:
        """Show who you are calling as: user, super-admin status, team and team role.

        Call this first when unsure whether you may manage a team or user:
        a super admin may manage every team; a team admin only their own team's
        members (not its admins); anyone else may manage none.
        """
        return await core.who_am_i(deps)

    @tool
    async def list_teams() -> str:
        """List teams with their members and each member's role (member or admin).

        A super admin sees every team; anyone else sees only their own team.
        """
        return await core.list_teams(deps)

    @tool
    async def list_users(query: str = "") -> str:
        """List known users with their email, id, team and team role.

        A super admin sees everyone; a team admin sees users in no team plus
        their own team's members (the users they can add or manage). A user is
        known only after their first sign-in to the platform.

        Args:
            query: Optional filter on email, name or id (exact match first,
                else substring), e.g. "alice@example.com" or "alice".
        """
        return await core.list_users(deps, query)

    @tool
    async def create_team(name: str) -> str:
        """Create a team. Super admin only. Idempotent: an existing team of that
        name is reported, not duplicated.

        Args:
            name: The new team's name, e.g. "Operations".
        """
        return await core.create_team(deps, name)

    @tool
    async def rename_team(team: str, new_name: str) -> str:
        """Rename a team. Super admin only.

        Args:
            team: The team's current name or id.
            new_name: Its new name.
        """
        return await core.rename_team(deps, team, new_name)

    @tool
    async def delete_team(team: str) -> str:
        """Delete a team; its members end up in no team. Super admin only.

        Refused while any workflow, agent, data source or script is shared with
        the team: change their visibility (set_resource_visibility) first.

        Args:
            team: The team's name or id.
        """
        return await core.delete_team(deps, team)

    @tool
    async def set_team_member(user: str, team: str, role: str = "member") -> str:
        """Add a user to a team, or change their role in it. Idempotent.

        Examples: "add alice@example.com to team Ops" ->
        set_team_member(user="alice@example.com", team="Ops");
        "make Bob an admin of team Ops" ->
        set_team_member(user="Bob", team="Ops", role="admin");
        "make Bob a regular member again" -> role="member".

        "admin" here means team admin (manages the team's membership). Super
        admin cannot be granted with this tool: it comes from identity-provider
        roles.

        Who may: a super admin, for any team, user and role (a user in another
        team is moved, as a user is in at most one team). A team admin, only
        for their own team, only for users in no team or already in it, and
        only with role "member": making, demoting or replacing a team admin is
        a super admin's call. Anyone else: nobody.

        Args:
            user: The user's email, name or id (see list_users).
            team: The team's name or id (see list_teams).
            role: "member" (default) or "admin".
        """
        return await core.set_team_member(deps, user, team, role)

    @tool
    async def remove_team_member(user: str, team: str) -> str:
        """Remove a user from a team; they end up in no team. Idempotent.

        Who may: a super admin, or an admin of that team for its non-admin
        members (only a super admin removes a team admin).

        Args:
            user: The user's email, name or id.
            team: The team's name or id.
        """
        return await core.remove_team_member(deps, user, team)

    @tool
    async def set_resource_visibility(kind: str, resource: str, visibility: str, team: str = "") -> str:
        """Change who can see a workflow, agent, data source or script, and which
        team owns it.

        Visibility: "public" (every user), "team" (members of one team; for a
        workflow they may also edit it) or "private" (its owner only). The
        resource keeps its owner; with "team" it belongs to the team.

        Example: "make workflow Daily report team owned by team Ops with team
        visibility" -> set_resource_visibility(kind="workflow",
        resource="Daily report", visibility="team", team="Ops").

        Who may: the resource's owner, an admin of the team it is shared with,
        or a super admin. Only a super admin may name a team other than their
        own; anyone else sharing with "team" gets their own team (omit team).
        Refused when it would break a reference (e.g. a public workflow using
        an agent being made private).

        Args:
            kind: "workflow", "agent", "datasource" or "script".
            resource: The resource's id or name.
            visibility: "public", "team" or "private".
            team: With visibility "team": the team's name or id. Omit for your
                own team.
        """
        return await core.set_resource_visibility(deps, kind, resource, visibility, team)

    @tool
    async def list_resource_grants(kind: str, resource: str) -> str:
        """List who a data source, agent or workflow has been shared with beyond
        its visibility: users and workflows, with their access and grant id.

        Who may: the resource's owner, an admin of the team it is shared with,
        or a super admin.

        Args:
            kind: "datasource", "agent" or "workflow".
            resource: The resource's id or name.
        """
        return await core.list_resource_grants(deps, kind, resource)

    @tool
    async def grant_resource_access(
        kind: str, resource: str, grantee: str, grantee_type: str = "user", access: str = "read",
    ) -> str:
        """Share a data source, agent or workflow with a user outside its team,
        or with one specific workflow. Granting again changes the access level.

        A user grant lets that user see it and use it in their own private
        workflows (and agents). A workflow grant lets that one workflow use it
        — e.g. team A's workflow calling team B's workflow or agent — while
        its editors still cannot pick it anywhere else.

        access: "read" or "read_write". On a data source, "read" allows only
        operations that do not write and "read_write" all of them. On an agent
        or a workflow, "read" is see/run/use and "read_write" also lets the
        user edit it; a workflow grantee always gets "read".

        Examples: "share data source CRM read-only with carol@example.com" ->
        grant_resource_access(kind="datasource", resource="CRM",
        grantee="carol@example.com"); "let workflow team-a-report call
        workflow enrich" -> grant_resource_access(kind="workflow",
        resource="enrich", grantee="team-a-report", grantee_type="workflow").

        Who may: the resource's owner, an admin of the team it is shared with,
        or a super admin. Public resources, the owner, members of its team and
        workflows that can already use it need no grant.

        Args:
            kind: "datasource", "agent" or "workflow".
            resource: The resource's id or name.
            grantee: The user's email, name or id, or the workflow's id or name.
            grantee_type: "user" (default) or "workflow".
            access: "read" (default) or "read_write".
        """
        return await core.grant_resource_access(deps, kind, resource, grantee, grantee_type, access)

    @tool
    async def revoke_resource_access(
        kind: str, resource: str, grantee: str, grantee_type: str = "user",
    ) -> str:
        """Revoke a user's or a workflow's grant on a data source, agent or
        workflow. Whatever relied on it fails on its next save or run.

        Who may: the resource's owner, an admin of the team it is shared with,
        or a super admin.

        Args:
            kind: "datasource", "agent" or "workflow".
            resource: The resource's id or name.
            grantee: The user's email, name or id, the workflow's id or name,
                or the grant id from list_resource_grants.
            grantee_type: "user" (default) or "workflow".
        """
        return await core.revoke_resource_access(deps, kind, resource, grantee, grantee_type)

    platform_tools = [list_workflows, get_workflow, run_workflow, list_runs, get_run, ask_user,
                      list_run_data, get_run_data_artifact,
                      read_run_data_artifact,
                      list_pending_approvals, get_approval,
                      create_workflow, update_workflow, delete_workflow,
                      list_agents, get_agent, create_agent, update_agent, delete_agent,
                      list_agent_concurrency, update_runner_concurrency,
                      list_runner_versions, set_runner_proxy_version, set_runner_auto_update, retry_runner_update,
                      list_definition_repos, get_definition_repo, create_definition_repo, update_definition_repo,
                      delete_definition_repo, sync_definition_repo,
                      list_runtime_pools, get_runtime_pool, create_runtime_pool, update_runtime_pool,
                      delete_runtime_pool, join_runtime_pool, leave_runtime_pool,
                      list_datasources, get_datasource, create_datasource, update_datasource,
                      list_scripts, get_script, create_script, update_script, delete_script,
                      get_event,
                      create_pubsub_datasource, list_pubsub_subscriptions,
                      resolve_google_file, create_google_sheets_datasource,
                      probe_google_sheet, list_sheet_bindings, get_sheet_binding,
                      save_sheet_binding, delete_sheet_binding, preview_sheet_binding,
                      compile_sheet_binding_code, get_sheet_binding_code,
                      edit_sheet_binding_code, activate_sheet_binding_code,
                      retest_sheet_binding_code, mark_sheet_binding_stale,
                      list_events, create_event, update_event, delete_event,
                      delete_datasource, import_datasource_schema,
                      create_datasource_from_schema,
                      add_datasource_operations_from_schema,
                      post_message, read_messages, read_thread,
                      send_direct_message, delete_message,
                      who_am_i, list_teams, list_users, create_team, rename_team,
                      delete_team, set_team_member, remove_team_member,
                      set_resource_visibility,
                      list_resource_grants, grant_resource_access, revoke_resource_access]

    # --- Run control tools ---
    #
    # These mutate live runs, so they need the ApplicationContainer (runners,
    # checkpoints, agent cleanup).  Same shared cores as the REST routes and
    # the /mcp/management surface; approvals made here are recorded with
    # approver_source="agent".
    if container is not None:

        @tool
        async def terminate_run(run_id: str) -> str:
            """Stop a running run immediately and mark it as FAILED.

            Irreversible: any agent container attached to the run is killed and
            the run is recorded with error "Terminated by user". Only runs that
            are currently running or waiting on an agent can be terminated; use
            retry_run afterwards if the work should continue.

            Args:
                run_id: The run ID to terminate.
            """
            try:
                run = await run_control.terminate_run(container, run_id)
            except RunControlError as exc:
                return f"Error ({exc.status_code}): {exc.detail}"
            return f"Run {run.id} terminated and marked failed."

        @tool
        async def retry_run(run_id: str) -> str:
            """Retry a FAILED run from its last completed step.

            Already-finished steps are kept and skipped; the failed step and
            every step after it are reset to pending and executed again. Returns
            as soon as the retry is scheduled — poll get_run for progress.

            Args:
                run_id: The run ID to retry. The run must be in status failed.
            """
            try:
                run, runner, resume_input = await run_control.retry_run(container, run_id)
            except RunControlError as exc:
                return f"Error ({exc.status_code}): {exc.detail}"
            _spawn_background(
                run_control._retry_graph(runner, run, container, resume_input),
                f"retry of run {run.id}",
            )
            return f"Run {run.id} retrying from the last completed step."

        @tool
        async def restart_from_step(run_id: str, step_id: str) -> str:
            """Re-run a run from a specific step, discarding that step's results.

            Irreversible: the outputs and statuses of *step_id* and of every
            later step are deleted before execution restarts. Steps before it are
            preserved. Cannot be used on a currently running, cancelled or
            rejected run. Returns as soon as the restart is scheduled.

            Args:
                run_id: The run ID to restart.
                step_id: The step to restart from (see get_run for step IDs).
            """
            try:
                run, runner, resume_input = await run_control.restart_from_step(
                    container, run_id, step_id
                )
            except RunControlError as exc:
                return f"Error ({exc.status_code}): {exc.detail}"
            _spawn_background(
                run_control._retry_graph(runner, run, container, resume_input),
                f"restart of run {run.id} from step '{step_id}'",
            )
            return f"Run {run.id} restarting from step '{step_id}'."

        @tool
        async def approve_run(run_id: str, corrections_json: str = "") -> str:
            """Approve a run that is paused at a human-approval step.

            The decision is final and the run continues immediately; it is
            recorded in the run's approval history as approver_source="agent".
            Only approve when the user has actually asked for it.

            Args:
                run_id: The run ID. The run must be waiting for approval.
                corrections_json: Optional JSON object of state corrections to
                    apply along with the approval (omit for a plain approval).
            """
            corrections: dict | None = None
            if corrections_json:
                try:
                    corrections = json.loads(corrections_json)
                except json.JSONDecodeError as exc:
                    return f"Invalid corrections_json: {exc}"
                if not isinstance(corrections, dict):
                    return "corrections_json must be a JSON object."
            try:
                run, runner = await run_control.approve_run(container, run_id)
            except RunControlError as exc:
                return f"Error ({exc.status_code}): {exc.detail}"
            _spawn_background(
                run_control._resume_approved(
                    runner, run, container, corrections,
                    approver_name="chat-agent",
                    approver_id=None,
                    approver_source="agent",
                ),
                f"approval resume of run {run.id}",
            )
            return f"Run {run.id} approved; resuming."

        @tool
        async def reject_run(run_id: str, reason: str = "") -> str:
            """Reject a run that is paused at a human-approval step.

            The decision is final: the run does not continue past the gate and
            ends up rejected (or takes the gate's rejection route). Recorded in
            the run's approval history as approver_source="agent".

            Args:
                run_id: The run ID. The run must be waiting for approval.
                reason: Optional explanation stored with the rejection.
            """
            try:
                run, runner = await run_control.reject_run(container, run_id)
            except RunControlError as exc:
                return f"Error ({exc.status_code}): {exc.detail}"
            _spawn_background(
                run_control._resume_rejected(
                    runner, run, container, reason or None,
                    approver_name="chat-agent",
                    approver_id=None,
                    approver_source="agent",
                ),
                f"rejection resume of run {run.id}",
            )
            return f"Run {run.id} rejected."

        platform_tools.extend([
            terminate_run, retry_run, restart_from_step, approve_run, reject_run,
        ])

    _platform_tool_names = {t.name for t in platform_tools}

    # ── tool resolution ──────────────────────────────────────────────────────

    def _mcp_tools() -> "list[BaseTool]":
        """MCP tools available right now, narrowed by the config allow-list.

        Resolved per invocation because servers are (re)connected while the
        process runs: the ``datasources`` server republishes its tool list on
        every data source save, and a frozen list would keep serving the old one.
        """
        if mcp_tools_provider is None or allowed_mcp_servers == set():
            return []
        try:
            available = mcp_tools_provider.get_tools()
        except Exception:
            logger.warning("chat_agent: could not read MCP tools", exc_info=True)
            return []
        selected = []
        for mcp_tool in available:
            # A platform tool of the same name wins — the built-ins are the
            # documented contract of this agent.
            if mcp_tool.name in _platform_tool_names:
                continue
            if allowed_mcp_servers is not None:
                server = mcp_tools_provider.get_tool_server(mcp_tool.name)
                if server not in allowed_mcp_servers:
                    continue
            selected.append(mcp_tool)
        return selected

    def _all_tools() -> list:
        return [*platform_tools, *_mcp_tools()]

    # bind_tools() re-runs only when the tool set actually changed.
    _bound_llms: dict[tuple[str, ...], Any] = {}

    def _bound_llm(tools: list):
        key = tuple(t.name for t in tools)
        bound = _bound_llms.get(key)
        if bound is None:
            bound = llm.bind_tools(tools)
            _bound_llms[key] = bound
        return bound

    # ── nodes ────────────────────────────────────────────────────────────────

    def _build_system_prompt() -> str:
        """Build system prompt with current workflow list injected."""
        defs = registry.list_definitions()
        if defs:
            workflow_lines = "\n".join(
                f"- **{d['id']}**: {(d.get('description') or '').strip()}"
                for d in defs
            )
            return f"{system_prompt_template}\n\nAvailable workflows:\n{workflow_lines}"
        return system_prompt_template

    async def agent(state: AssistantState, config: RunnableConfig) -> dict:
        from langchain_core.messages import SystemMessage
        messages = [SystemMessage(content=_build_system_prompt())] + list(state.get("messages", []))
        response = await _bound_llm(_all_tools()).ainvoke(messages, config)
        return {"messages": [response]}

    async def tools_node(state: AssistantState, config: RunnableConfig) -> Any:
        """ToolNode over the current tool set (see ``_mcp_tools``)."""
        return await ToolNode(_all_tools()).ainvoke(state, config)

    def route(state: AssistantState) -> str:
        msgs = state.get("messages", [])
        if not msgs:
            return END
        last = msgs[-1]
        if isinstance(last, AIMessage) and getattr(last, "tool_calls", None):
            return "tools"
        return END

    # ── graph ────────────────────────────────────────────────────────────────

    sg: StateGraph = StateGraph(AssistantState)
    sg.add_node("agent", agent)
    sg.add_node("tools", tools_node)

    sg.add_edge(START, "agent")
    sg.add_conditional_edges("agent", route, {"tools": "tools", END: END})
    sg.add_edge("tools", "agent")

    return sg.compile(checkpointer=checkpointer or MemorySaver())
