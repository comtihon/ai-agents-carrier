"""Drive an agent step over ACP (Agent Client Protocol) through acp-web-proxy.

Used for agent definitions with ``protocol: "acp"``. The pod runs
acp-web-proxy in front of an ACP agent (pi-carrier-agent, claude-agent-acp,
codex-acp, …); carrier is the ACP client over a WebSocket:

    spawn (existing runtime, ACP_PROXY_TOKEN in env)
    → _proxy/launch → initialize → session/new {cwd, mcpServers, _meta}
    → session/prompt, streaming session/update into run state
    → stopReason → raw output {result, token_usage, …}

The raw output then goes through the same post-processing as every agent
(``_finalize_agent_output``): structured extraction, meta-LLM gate, mapping.

Replaces the HTTP poll protocol's moving parts: no /poll loop (updates are
pushed), no idle meta-LLM recovery (the proxy buffers and replays frames over a
reconnect; a carrier restart re-attaches by connection id), no /start resend.
"""

from __future__ import annotations

import asyncio
import json
import logging
import re
import secrets
import time
from collections import deque
from datetime import datetime, timedelta, timezone
from typing import TYPE_CHECKING, Any, NoReturn

from app.application.concurrency import ConcurrencySlot, queue_reporter, runtime_for
from app.steps.agent_start import fire_agent_on_start
from app.application.runners import RunnerOffline
from app.core.config import BRAIN_MCP_NAME, DATASOURCES_MCP_NAME
from app.domain.models.runner import AgentLimit
from app.infrastructure.net.redact import REDACTED, redact_text, redact_url_params
from app.infrastructure.acp.client import AcpConnection, AcpError, AcpMethodError, to_ws_url
from app.services import agent_inbox
from app.steps.acp_limits import LimitInfo, classify_limit
from app.application.runner_workspaces import workspace_state_key
from app.steps.acp_runner_workspace import WorkspaceUnavailable, runner_workspace

if TYPE_CHECKING:  # pragma: no cover
    from app.core.config import Settings
    from app.domain.models.agent_definition import AgentDefinition

logger = logging.getLogger(__name__)

PROTOCOL_VERSION = 1
CLIENT_INFO = {"name": "ai-agents-carrier", "version": "1"}
DEFAULT_CWD = "/workspace"
PROGRESS_FLUSH_S = 2.0
ANSWER_TIMEOUT_S = 30 * 60
# Patched by tests: how a parked step waits.
_sleep = asyncio.sleep

# Transient limits (overloaded, rate limited) waited out in the session before
# they count as the account's quota.
TRANSIENT_RETRIES = 5

CONTINUE_PROMPT = (
    "You were interrupted by a usage limit before you finished. Continue the task from where "
    "you stopped; do not redo work that is already done."
)

# Where a step that stopped on its account's usage limit leaves what the next
# attempt needs to go on (run.state key + step id): the ACP session, the
# working directory and the workspace archive's run, and the agent's last plan.
QUOTA_CHECKPOINT_PREFIX = "_quota_checkpoint_"
# How many progress lines (agent messages, tool calls) the checkpoint keeps.
CHECKPOINT_RECENT_LINES = 40


def quota_checkpoint_key(step_id: str) -> str:
    """The run.state key of *step_id*'s quota checkpoint."""
    return f"{QUOTA_CHECKPOINT_PREFIX}{step_id}"


def resume_note(checkpoint: dict[str, Any]) -> str:
    """What a new session is told when its predecessor's session cannot be reloaded.

    The files are already in the working directory (kept on the machine or
    restored from the workspace archive); the plan and the last progress lines
    are all that is left of the conversation.
    """
    parts = [
        "## Resumed after a usage limit",
        "An earlier attempt at this task stopped when the agent's account ran out of quota. "
        "Its working directory is your current directory: inspect it (e.g. `git status`, "
        "`git log`, notes or logs it left) and continue from there. Do not redo work that is "
        "already done or already pushed.",
    ]
    plan = str(checkpoint.get("plan") or "").strip()
    if plan:
        parts += ["### Its plan when it stopped", plan]
    recent = [str(line) for line in checkpoint.get("recent") or [] if line]
    if recent:
        parts += ["### Its last steps (oldest first)", "\n".join(f"- {line[:500]}" for line in recent)]
    return "\n\n".join(parts)


def usable_checkpoint(
    checkpoint: dict[str, Any] | None, agent_id: str, runner_id: str | None, acp_agent: str | None,
) -> dict[str, Any] | None:
    """What of *checkpoint* this attempt can use; None when nothing.

    A checkpoint of another agent is ignored. The session and the directory
    belong to the machine (and ACP agent) that ran the earlier attempt: on
    another one only the plan, the progress and the workspace archive's run
    are kept.
    """
    if not isinstance(checkpoint, dict) or checkpoint.get("agent_id") not in (None, agent_id):
        return None
    usable = dict(checkpoint)
    if usable.get("runner_id") != runner_id or usable.get("acp_agent") != acp_agent:
        usable.pop("session_id", None)
        usable.pop("cwd", None)
    return usable


# ─── translation ─────────────────────────────────────────────────────────────


def to_acp_mcp_servers(mcp_servers: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    """carrier agent_config.mcp_servers → ACP session/new mcpServers."""
    out: list[dict[str, Any]] = []
    for s in mcp_servers or []:
        name = s.get("name")
        if not name:
            continue
        env = [{"name": k, "value": str(v)} for k, v in (s.get("env") or {}).items()]
        if s.get("transport") == "stdio":
            cmd = list(s.get("command") or [])
            if not cmd:
                continue
            out.append({"name": name, "command": cmd[0], "args": cmd[1:], "env": env})
        else:
            headers = []
            if s.get("api_key"):
                headers.append({"name": "Authorization", "value": f"Bearer {s['api_key']}"})
            kind = "sse" if s.get("transport") == "sse" else "http"
            out.append({"type": kind, "name": name, "url": s.get("url", ""), "headers": headers})
    return out


def build_prompt_text(input_data: dict[str, Any]) -> str:
    """The task as one user message: the main ask first, then named sections.

    The system prompt is NOT part of it — it travels in session/new ``_meta``
    and the agent applies it as a real system prompt.
    """
    main_keys = ("request", "task", "prompt")
    main = next((input_data[k] for k in main_keys if isinstance(input_data.get(k), str) and input_data[k].strip()), None)
    parts: list[str] = [main] if main else []
    for key, value in input_data.items():
        if key in main_keys and value == main:
            continue
        if key.startswith("_") or key == "clarification_context" or value in (None, "", [], {}):
            continue
        body = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, indent=2, default=str)
        parts.append(f"## {key}\n{body}")
    if input_data.get("clarification_context"):
        ctx = input_data["clarification_context"]
        body = ctx if isinstance(ctx, str) else json.dumps(ctx, ensure_ascii=False, indent=2, default=str)
        parts.append(f"## Clarification context\n{body}")
    return "\n\n".join(parts) if parts else json.dumps(input_data, ensure_ascii=False, default=str)


def has_expected_fields(text: str, fields: list[str]) -> bool:
    """Whether *text* carries at least one of the output-protocol fields as JSON/YAML."""
    if not fields:
        return True
    from app.steps.agent_outcome import strip_status_lines

    text = strip_status_lines(text)
    candidates = [text]
    fence = re.search(r"```(?:yaml|json)?\s*\n?(.*)\n?\s*```", text, re.DOTALL | re.IGNORECASE)
    if fence:
        candidates.insert(0, fence.group(1))
    for c in candidates:
        for loader in (json.loads, _yaml_load):
            try:
                parsed = loader(c.strip())
            except Exception:
                continue
            if isinstance(parsed, dict) and any(f in parsed for f in fields):
                return True
    return False


def reports_failure(text: str) -> bool:
    """Whether the agent's reply carries a ``STEP_STATUS: failed`` line."""
    from app.steps.agent_outcome import FAILED_STATUSES, extract_status

    _, status, _ = extract_status({"result": text})
    return status in FAILED_STATUSES


def _yaml_load(text: str) -> Any:
    import yaml

    return yaml.safe_load(text)


def pick_permission_option(
    params: dict[str, Any], blocked_commands: list[str], reject_kinds: list[str] | None = None,
) -> dict[str, Any]:
    """Answer session/request_permission for a headless run.

    Allow (once) unless the tool call runs a blocked command, or its ACP tool
    kind (``edit``, ``delete``, ``move``, ``execute``, ``fetch``, ...) is one
    of *reject_kinds* — then reject.
    """
    options = params.get("options") or []
    tool_call = params.get("toolCall") or {}
    raw = json.dumps(tool_call.get("rawInput") or {}, default=str) + " " + str(tool_call.get("title") or "")
    blocked = any(re.search(rf"(^|[\s\"'/;&|]){re.escape(cmd)}($|[\s\"';&|])", raw) for cmd in blocked_commands if cmd)
    kind = str(tool_call.get("kind") or "").lower()
    if kind and kind in {str(k).lower() for k in reject_kinds or ()}:
        blocked = True

    def first(kinds: tuple[str, ...]) -> dict[str, Any] | None:
        for kind in kinds:
            for opt in options:
                if opt.get("kind") == kind:
                    return opt
        return None

    choice = first(("reject_once", "reject_always")) if blocked else first(("allow_once", "allow_always"))
    if choice is None and options and not blocked:
        choice = options[0]
    if choice is None:
        return {"outcome": {"outcome": "cancelled"}}
    return {"outcome": {"outcome": "selected", "optionId": choice.get("optionId")}}


# ─── run state sink ──────────────────────────────────────────────────────────


class _ProgressSink:
    """Batches agent progress into run.state, the way the poll loop did."""

    def __init__(self, run_repository: Any, run_id: str, step_id: str) -> None:
        self.repo = run_repository
        self.run_id = run_id
        self.step_id = step_id
        self.pending: list[str] = []
        self.active_tools: dict[str, str] = {}
        # Per open tool call: its title, and whether its input was shown yet
        # (Claude Code sends the input in a later tool_call_update).
        self.tool_titles: dict[str, str] = {}
        self.tool_detailed: set[str] = set()
        self.context_usage: dict[str, Any] | None = None
        # The last `_claude/rateLimit` meta (status, resetsAt, …) of the turn.
        self.rate_limit: dict[str, Any] | None = None
        # The last progress lines and plan, for a quota checkpoint.
        self.recent: deque[str] = deque(maxlen=CHECKPOINT_RECENT_LINES)
        self.last_plan: str | None = None
        self._last_flush = 0.0
        self._lock = asyncio.Lock()

    def add(self, line: str) -> None:
        line = line.strip()
        if line:
            self.pending.append(line[:4000])
            self.recent.append(line[:1000])
            if line.startswith("plan:"):
                self.last_plan = line[len("plan:"):].strip()[:4000]

    async def maybe_flush(self, force: bool = False) -> None:
        if not force and time.monotonic() - self._last_flush < PROGRESS_FLUSH_S:
            return
        await self.flush()

    async def flush(self) -> None:
        if self.repo is None:
            self.pending.clear()
            return
        async with self._lock:
            self._last_flush = time.monotonic()
            lines, self.pending = self.pending, []
            try:
                run = await self.repo.get(self.run_id)
                if run is None:
                    return
                state = dict(run.state or {})
                key = f"_agent_progress_{self.step_id}"
                if lines:
                    state[key] = list(state.get(key) or []) + lines
                state["_active_tools"] = sorted(set(self.active_tools.values()))
                if self.context_usage is not None:
                    state[f"_live_context_usage_{self.step_id}"] = self.context_usage
                run.state = state
                run.touch()
                await self.repo.update(run)
            except Exception:
                logger.debug("progress flush failed for run %s", self.run_id, exc_info=True)

    async def reset_recovery_attempts(self) -> None:
        """The run reached a point it can safely wait at (a concurrency queue, a slot): a startup recovery
        that got here did not take the server down, so it must not count towards the crash-loop guard."""
        reset = getattr(self.repo, "reset_recovery_attempts", None)
        if reset is None:
            return
        try:
            await reset(self.run_id)
        except Exception:
            logger.debug("recovery_attempts reset failed for run %s", self.run_id, exc_info=True)

    async def set_state(self, key: str, value: Any) -> None:
        """Set (None: remove) one key of run.state right away (re-read + write)."""
        if self.repo is None:
            return
        async with self._lock:
            try:
                run = await self.repo.get(self.run_id)
                if run is None:
                    return
                state = dict(run.state or {})
                if value is None:
                    state.pop(key, None)
                else:
                    state[key] = value
                run.state = state
                run.touch()
                await self.repo.update(run)
            except Exception:
                logger.debug("state update failed for run %s", self.run_id, exc_info=True)


# ─── executor ────────────────────────────────────────────────────────────────


async def run_acp_agent(
    *,
    step: dict[str, Any],
    agent_def: "AgentDefinition",
    input_data: dict[str, Any],
    agent_config: dict[str, Any],
    runtime: Any,
    run_id: str,
    task_key: str,
    callback_base_url: str,
    settings: "Settings",
    run_repository: Any = None,
    agent_task_repository: Any = None,
    runner_hub: Any = None,
    agent_backend: Any = None,
    workflow_id: str | None = None,
    concurrency_backend: Any = None,
    resume_checkpoint: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Run one agent step over ACP; returns the raw output for _finalize_agent_output.

    The agent runs in a pod (``runtime.spawn``) or, with ``default_runtime:
    "runner"``, on a machine connected with acp-web-proxy, which dials carrier
    (app.application.runners). A transient limit (overloaded, rate limited) is
    waited out in the session. When the account runs out of quota the step
    ends with a ``UsageLimitError`` and leaves a checkpoint in run.state
    (``quota_checkpoint_key``): its session, working directory and plan.

    *resume_checkpoint*: such a checkpoint of an earlier attempt. The step
    then works in that attempt's directory (the files are still on the
    machine, or restored from the workspace archive) and reloads its session
    with ``session/load``; an agent that cannot reload it starts a new session
    told what the earlier attempt did (``resume_note``).

    With a concurrency limit on the agent's runtime (app.application.concurrency)
    the step first waits for a slot, holds it while the agent works, and gives
    it up while parked on a usage limit.
    """
    step_id = step["id"]
    sink = _ProgressSink(run_repository, run_id, step_id)
    # Set once the step is over; a human's late answer must then not take the slot.
    step_over = asyncio.Event()
    chunks: list[str] = []
    turn_text: list[str] = []
    blocked = list(agent_config.get("blocked_commands") or [])
    # Per-agent ACP session settings (agent_input), all optional and generic:
    #   blocked_commands       — more commands whose permission requests are rejected;
    #   reject_tool_kinds      — ACP tool kinds whose permission requests are rejected;
    #   acp_session_mode       — mode set with session/set_mode on every new or
    #                            loaded session (the adapter's own modes);
    #   system_prompt_in_prompt — also send the system prompt at the top of the
    #                            first prompt, for adapters without a system-prompt slot.
    _agent_input = agent_def.agent_input or {}
    blocked += [str(c) for c in _agent_input.get("blocked_commands") or [] if c]
    reject_kinds = [str(k) for k in _agent_input.get("reject_tool_kinds") or [] if k]
    session_mode = _agent_input.get("acp_session_mode")
    session_mode = str(session_mode) if session_mode else None
    #   acp_config_options     — {configId: value}, each set with
    #                            session/set_config_option on every new or loaded
    #                            session, e.g. {"model": "gpt-6-luna",
    #                            "reasoning_effort": "low"} for codex-acp.
    config_options = {
        str(k): v for k, v in (_agent_input.get("acp_config_options") or {}).items() if k and v is not None
    }
    prompt_carries_system = bool(_agent_input.get("system_prompt_in_prompt"))
    # While session/load replays the conversation, its updates are history.
    loading = False
    # gs:// URI of a runner's workspace archive, once the proxy uploaded it.
    workspace_uri: str | None = None
    workspace_uploaded = False
    # Files the agent changed in the workspace, summed over its turns.
    workspace_changes: dict[str, set[str]] = {"added": set(), "modified": set(), "deleted": set()}
    workspace_truncated = False
    workspace_restore: str | None = None

    async def on_notification(method: str, params: dict[str, Any]) -> None:
        nonlocal workspace_uploaded, workspace_truncated
        if method == "session/update":
            if loading:
                return
            _apply_update(params.get("update") or {}, sink, chunks, turn_text)
            await sink.maybe_flush()
        elif method == "_proxy/agent_exited":
            sink.add(f"agent exited (code {params.get('code')})")
        elif method == "_proxy/workspace":
            event = params.get("event")
            if event == "uploaded":
                workspace_uploaded = True
                changes = params.get("changes") or {}
                workspace_truncated = workspace_truncated or bool(changes.get("truncated"))
                _merge_workspace_changes(workspace_changes, changes)
            elif event == "unchanged":
                pass
            else:
                sink.add(f"workspace upload failed: {params.get('error')}")

    async def _take_slot_back() -> bool:
        """Take the slot again after a question; False if the step ended meanwhile.

        A question handler runs in the connection's own task, not the step's:
        the step may be over (cancelled, agent gone, connection lost). Then
        the slot stays free; taking it would leak it, as nothing would release
        it again. Waiting in the queue stops as soon as the step ends.
        """
        over = asyncio.ensure_future(step_over.wait())
        acq: asyncio.Future | None = None
        try:
            while not step_over.is_set():
                acq = asyncio.ensure_future(slot.acquire())
                await asyncio.wait({acq, over}, return_when=asyncio.FIRST_COMPLETED)
                if not acq.done():
                    acq.cancel()  # the step ended: leave the queue
                    await asyncio.gather(acq, return_exceptions=True)
                    break
                if acq.exception() is None:
                    if not step_over.is_set():
                        sink.add("▶ answer received; runtime slot taken again")
                        return True
                    break
                # The turn must not go on unleased: the lease store is the
                # only way acquire fails, so keep trying until it is back.
                logger.warning(
                    "[step '%s'] agent '%s': taking the runtime slot back failed; retrying",
                    step_id, agent_def.id, exc_info=acq.exception(),
                )
                await asyncio.wait({over}, timeout=5)
            if slot.held:  # got it just as the step ended
                await slot.release()
            return False
        finally:
            over.cancel()
            if acq is not None and not acq.done():  # this handler was cancelled: leave the queue
                acq.cancel()
                await asyncio.gather(acq, return_exceptions=True)

    async def on_request(method: str, params: dict[str, Any]) -> Any:
        if method == "session/request_permission":
            answer = pick_permission_option(params, blocked, reject_kinds)
            if answer["outcome"].get("optionId") and any(
                o.get("optionId") == answer["outcome"]["optionId"] and str(o.get("kind", "")).startswith("reject")
                for o in params.get("options") or []
            ):
                title = str((params.get("toolCall") or {}).get("title") or "a tool call")
                sink.add(f"permission refused: {title[:200]}")
            return answer
        if method == "_carrier/ask":
            from app.infrastructure.orchestration.usage_limits import notify_runtime_answered

            # Waiting for a human uses no quota and no compute: the runtime has
            # quota (it just answered), and its concurrency slot is free for
            # others until the answer comes.
            await notify_runtime_answered()
            held = slot.held and not step_over.is_set()
            if held:
                await slot.release()
                sink.add("⏸ waiting for an answer; runtime slot released")
            try:
                answer = await _ask_human(run_repository, run_id, str(params.get("question") or ""), params.get("options"))
            finally:
                # Also when asking failed: the turn goes on, so it needs its slot.
                if held and not await _take_slot_back():
                    answer = None
            return {"cancelled": True} if answer is None else {"answer": answer}
        raise AcpError(f"carrier does not implement {method}")

    agent_input = agent_def.agent_input or {}
    # Agent-specific options for the ACP adapter, passed through untouched as
    # ``_meta.claudeCode.options`` (claude-agent-acp hands them to the Claude
    # Agent SDK, e.g. ``disallowedTools``). Carrier does not interpret them.
    cc_options = agent_input.get("claude_code_options")
    cc_options = cc_options if isinstance(cc_options, dict) and cc_options else None
    on_runner = agent_def.default_runtime == "runner"
    hub = None
    runner = None
    if on_runner:
        from app.application.runners import get_runner_hub
        hub = runner_hub or get_runner_hub()
        runner = await hub.backend.get_runner(agent_def.runner_id or "") if hub.backend is not None else None
        if runner is None:
            raise RuntimeError(
                f"[step '{step_id}'] runner '{agent_def.runner_id}' of agent '{agent_def.id}' no longer exists "
                "(it was disconnected in carrier); connect the machine again or pick another agent"
            )
    runner_agent = agent_def.acp_agent or (runner.default_agent if runner else None)
    checkpoint = usable_checkpoint(resume_checkpoint, agent_def.id, runner.id if runner else None, runner_agent)
    runner_wait_s = float(agent_input.get("runner_wait_s") or getattr(settings, "acp_runner_wait_s", 600))
    cwd: str | None = None
    agent_tz = runner.tz if runner else None

    # A slot of the agent's runtime, when its concurrency is limited.
    rt_key, rt_limit = await runtime_for(agent_def, runner, agent_backend)
    on_wait, on_acquired = queue_reporter(sink, step_id, rt_key, rt_limit, agent_def.id)
    slot = ConcurrencySlot(
        rt_key, rt_limit,
        {"id": task_key, "run_id": run_id, "step_id": step_id, "agent_id": agent_def.id, "workflow_id": workflow_id},
        backend=concurrency_backend,
        ttl_s=float(getattr(settings, "agent_concurrency_ttl_s", 120)),
        poll_s=float(getattr(settings, "agent_concurrency_poll_s", 2.0)),
        on_wait=on_wait, on_acquired=on_acquired,
    )

    # Re-attach to a turn still running (or parked) from before a restart.
    stored = await agent_task_repository.get_task(task_key) if agent_task_repository is not None else None
    acp_state = (stored or {}).get("acp") if isinstance(stored, dict) else None

    agent_url: str | None = None
    token: str | None = None
    conn: AcpConnection | None = None
    session_id: str | None = None
    prompt_id: int | None = None
    prompt_future: asyncio.Future | None = None
    caps: dict[str, Any] = {}
    transient_attempts = 0
    reattach_seq = 0

    def new_conn(connection_id: str | None = None, first_id: int = 1) -> AcpConnection:
        if runner is not None:
            return AcpConnection(
                None, None,
                opener=hub.opener(runner.id, wait_s=runner_wait_s),
                connection_id=connection_id, first_id=first_id,
                on_notification=on_notification, on_request=on_request,
                send_timeout=runner_wait_s + 60,
            )
        return AcpConnection(
            to_ws_url(agent_url or ""), token or "",
            connection_id=connection_id, first_id=first_id,
            on_notification=on_notification, on_request=on_request,
        )

    # Connections this step opened on the runner, for the run's clean-up
    # (app.services.agent_cleanup) to stop should the step be abandoned.
    tracked: set[str] = set()

    def track(c: AcpConnection) -> None:
        if runner is not None and c.connection_id:
            tracked.add(c.connection_id)
            hub.track_connection(run_id, runner.id, c.connection_id)

    async def open_connection() -> AcpConnection:
        """A new proxy connection with the agent launched and initialized."""
        nonlocal caps, workspace_restore
        wait_key = f"_runner_wait_{step_id}"
        waiting = runner is not None and not hub.is_online(runner.id)
        if waiting:
            sink.add(f"waiting for machine '{runner.name}' to come online")
            await sink.set_state(wait_key, {"runner_id": runner.id, "runner_name": runner.name, "since": _iso(_utcnow())})
        c = new_conn()
        try:
            await c.connect()
        except Exception as exc:
            if runner is not None and isinstance(exc, RunnerOffline):
                raise RuntimeError(f"[step '{step_id}'] machine '{runner.name}' is offline: {exc}") from exc
            raise
        finally:
            if waiting:
                await sink.set_state(wait_key, None)
        track(c)
        launch_params: dict[str, Any] = {}
        if runner_agent:
            launch_params["agent"] = runner_agent
        if runner is not None:
            workspace = await launch_workspace()
            if workspace is not None:
                launch_params["config"] = {"workspace": workspace}
        launched = await c.request("_proxy/launch", launch_params, timeout=600)
        c.connection_id = c.connection_id or (launched or {}).get("connection_id")
        restore = ((launched or {}).get("workspace") or {}).get("restore")
        if restore:
            workspace_restore = restore
            sink.add({"restored": f"workspace restored from {workspace_uri}",
                      "empty": "workspace starts empty (nothing uploaded yet)",
                      "kept": "workspace kept from the previous launch",
                      "replaced": f"workspace replaced by a newer archive from {workspace_uri}",
                      }.get(restore, f"workspace: {restore}"))
        init = await c.request("initialize", {
            "protocolVersion": PROTOCOL_VERSION,
            "clientCapabilities": {"fs": {"readTextFile": False, "writeTextFile": False}, "terminal": False},
            "clientInfo": CLIENT_INFO,
        }, timeout=300)
        auth_method = agent_input.get("acp_auth_method")
        if auth_method:
            await c.request("authenticate", {"methodId": auth_method}, timeout=120)
        caps = (init or {}).get("agentCapabilities") or {}
        return c

    async def session_cwd() -> str:
        nonlocal runner, cwd
        if cwd is None:
            if runner is not None:
                # The machine reports its workspace when it connects.
                runner = await hub.backend.get_runner(runner.id) or runner
            cwd = _session_cwd(agent_def, runner, run_id)
            reused = checkpoint is not None and bool(checkpoint.get("cwd"))
            if reused:
                # The earlier attempt's directory: its files are still there. It
                # stays recorded under that attempt's run only, so cleaning up
                # this one (a restart closes an in-flight attempt) cannot delete
                # it; the machine's workspace autoclean removes it in the end.
                cwd = str(checkpoint["cwd"])
            if runner is not None and not reused and not (agent_def.agent_input or {}).get("acp_cwd"):
                # Record the directory so runner_workspaces can remove it when the run ends.
                # A configured acp_cwd is the user's own directory and is never recorded.
                _add_ws = getattr(sink.repo, "add_runner_workspace", None)
                if callable(_add_ws):
                    try:
                        from app.domain.models.graph_run import RunnerWorkspace
                        await _add_ws(sink.run_id, RunnerWorkspace(step_id=step_id, runner_id=runner.id, dir=cwd))
                    except Exception:
                        logger.warning(
                            "run %s: failed to record runner workspace step %s dir %s on machine %s",
                            sink.run_id, step_id, cwd, runner.id, exc_info=True,
                        )
                else:
                    # Legacy fallback: store in run.state for repos without add_runner_workspace.
                    await sink.set_state(workspace_state_key(step_id), {"runner_id": runner.id, "dir": cwd})
        return cwd

    async def launch_workspace() -> dict[str, Any] | None:
        """Signed URLs the runner syncs the session directory with (``s3`` addon)."""
        nonlocal workspace_uri
        cwd = await session_cwd()
        root = ((runner.labels or {}).get("workspace") or "").rstrip("/\\")
        try:
            found = await runner_workspace(agent_config, cwd, settings)
        except WorkspaceUnavailable as exc:
            sink.add(f"workspace not synced: {exc}")
            return None
        if found is None:
            return None
        if not root or not cwd.startswith(root + ("\\" if runner.os == "win32" else "/")):
            sink.add(f"workspace not synced: {cwd} is outside the machine's workspace {root or '(none reported)'}")
            return None
        workspace, workspace_uri = found
        return workspace

    def session_mcp_servers() -> list[dict[str, Any]]:
        servers = agent_config.get("mcp_servers") or []
        if runner is not None:
            # A user's machine gets scoped grants only (data sources, shared
            # memory, the credential broker), never a raw MCP token.
            from app.application.agent_broker import strip_raw_credentials

            servers, withheld = strip_raw_credentials(servers)
            if withheld:
                sink.add(
                    "MCP servers that need a carrier credential are not offered to a runner "
                    f"(enable MCP_BROKER_ENABLED to broker them): {', '.join(withheld)}"
                )
        if runner is not None and hasattr(settings, "resolved_runner_mcp_datasources_url"):
            # The bridge's agent address is cluster-internal; a machine dials the public one.
            runner_url = settings.resolved_runner_mcp_datasources_url()
            servers = [{**s, "url": runner_url} if s.get("name") == DATASOURCES_MCP_NAME else s for s in servers]
        if runner is not None and hasattr(settings, "resolved_runner_mcp_brain_url"):
            # Same for the shared memory bridge.
            brain_url = settings.resolved_runner_mcp_brain_url()
            servers = [{**s, "url": brain_url} if s.get("name") == BRAIN_MCP_NAME else s for s in servers]
        mcp_servers = to_acp_mcp_servers(servers)
        mcp_caps = caps.get("mcpCapabilities") or {}
        dropped = [
            s["name"] for s in mcp_servers
            if (s.get("type") == "http" and not mcp_caps.get("http"))
            or (s.get("type") == "sse" and not mcp_caps.get("sse"))
        ]
        if dropped:
            sink.add(f"agent cannot reach MCP servers over HTTP/SSE, skipped: {', '.join(dropped)}")
            mcp_servers = [s for s in mcp_servers if s["name"] not in dropped]
        return mcp_servers

    def acp_record(**extra: Any) -> dict[str, Any]:
        assert conn is not None
        return {
            "agent_url": agent_url, "token": token, "runner_id": runner.id if runner else None,
            "connection_id": conn.connection_id, "session_id": session_id, "prompt_id": prompt_id,
            "next_id": conn.peek_next_id(), "received": conn.received, **extra,
        }

    async def save_acp(status: str, **extra: Any) -> None:
        if agent_task_repository is not None:
            await agent_task_repository.update_task(task_key, {"status": status, "acp": acp_record(**extra)})

    async def send_prompt(text: str) -> None:
        nonlocal prompt_id, prompt_future
        assert conn is not None
        prompt_id = conn.next_id()
        await save_acp("working")
        prompt_future = asyncio.ensure_future(conn.request("session/prompt", {
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": text}],
        }, req_id=prompt_id))

    async def save_checkpoint(now: datetime) -> None:
        """Leave what the next attempt needs to go on where this one stopped."""
        earlier = resume_checkpoint if isinstance(resume_checkpoint, dict) else {}
        record: dict[str, Any] = {
            "agent_id": agent_def.id,
            "task_key": task_key,
            "runner_id": runner.id if runner else None,
            "acp_agent": runner_agent,
            "session_id": session_id,
            "cwd": cwd,
            # The run whose id names the workspace archive: the first attempt's,
            # so every attempt restores and uploads the same one.
            "workspace_run_id": earlier.get("workspace_run_id") or run_id,
            "workspace_uri": workspace_uri,
            "plan": sink.last_plan or earlier.get("plan"),
            "recent": list(sink.recent),
            "limited_at": _iso(now),
        }
        await sink.set_state(quota_checkpoint_key(step_id), record)

    async def give_up_quota(limit: LimitInfo, exc: BaseException | None = None) -> NoReturn:
        """The agent's account is out of quota: end the step with a classified ``UsageLimitError``.

        The workflow's quota queue decides what happens next (fail, or park the
        run until the reset). What the next attempt needs to go on is left in
        run.state (``quota_checkpoint_key``); the workspace itself was uploaded
        by the proxy when the failed turn ended (an ``s3`` addon), and on a
        runner its directory is kept on the machine.
        """
        from app.infrastructure.orchestration import usage_limits as ul

        policy = ul.UsageLimitPolicy.from_settings(settings)
        now = _utcnow()
        kind = "credits_exhausted" if limit.kind == "quota_exhausted" else limit.kind
        if limit.resets_at is not None:
            resume_at = max(limit.resets_at, now) + timedelta(seconds=policy.margin_s)
            source = "reset"
        else:
            resume_at, source = now + timedelta(seconds=policy.retry_s), "retry"
        if runner is not None and runner_agent:
            await hub.set_limit(runner.id, runner_agent, AgentLimit(until=limit.resets_at, kind=limit.kind, message=limit.message, updated_at=now))
        _flush_text(sink, chunks)
        sink.add(f"⏸ {_limit_words(limit.kind)}" + (f": {limit.message}" if limit.message else ""))
        await sink.flush()
        if agent_task_repository is not None:
            # Not re-attachable as a running turn: the next attempt reloads the
            # session from the checkpoint instead.
            await agent_task_repository.update_task(task_key, {"status": "limited", "acp": None})
        await save_checkpoint(now)
        logger.info("[step '%s'] agent '%s' out of quota (%s): %s", step_id, agent_def.id, limit.kind, limit.message)
        raise ul.UsageLimitError(ul.UsageLimit(
            kind=kind, message=limit.message, resets_at=limit.resets_at, resume_at=resume_at, source=source,
        )) from exc

    async def backoff(limit: LimitInfo) -> None:
        """A transient limit (provider overloaded, rate limited): wait a little in the session, then go on.

        After ``TRANSIENT_RETRIES`` waits it is treated as the account's quota.
        """
        nonlocal transient_attempts
        transient_attempts += 1
        if transient_attempts > TRANSIENT_RETRIES:
            await give_up_quota(limit)
        delay = min(60 * 2 ** (transient_attempts - 1), 900)
        sink.add(f"⏸ {_limit_words(limit.kind)} — retrying in {delay}s" + (f": {limit.message}" if limit.message else ""))
        await sink.flush()
        logger.info("[step '%s'] %s; retrying in %ss", step_id, limit.kind, delay)
        # A waiting step does not occupy its runtime: others may run meanwhile.
        await slot.release()
        await _sleep(delay)
        await slot.acquire()
        sink.add("▶ resuming")

    async def resume_session() -> None:
        """Make ``conn`` a live connection to ``session_id`` again."""
        nonlocal conn, loading
        if conn is not None and not conn.started:
            # Parked before a restart: re-attach where we stopped reading.
            try:
                await conn.connect(last_seq=reattach_seq)
                return
            except Exception as exc:
                logger.info("[step '%s'] stored ACP connection is gone (%s); reloading the session", step_id, exc)
                await conn.close()
                conn = None
        if conn is not None and not conn.lost:
            return
        if conn is not None:
            await conn.close()
        conn = await open_connection()
        if not caps.get("loadSession"):
            raise RuntimeError(f"[step '{step_id}'] the agent's connection was lost and it cannot reload its session (no loadSession)")
        loading = True
        try:
            load: dict[str, Any] = {"sessionId": session_id, "cwd": await session_cwd(), "mcpServers": session_mcp_servers()}
            if cc_options:
                # The adapter rebuilds a loaded session from this request's own _meta.
                load["_meta"] = {"claudeCode": {"options": cc_options}}
            await conn.request("session/load", load, timeout=900)
        finally:
            loading = False
        await apply_session_mode()
        # A reloaded session is mid-task: a refused option must not end it.
        await apply_config_options(strict=False)

    async def reload_checkpoint_session(meta: dict[str, Any]) -> bool:
        """Load the checkpoint's session on ``conn``; False when the agent cannot.

        The load carries this attempt's ``_meta`` (fresh grants: the earlier
        attempt's were revoked when it ended). A failed load leaves ``conn``
        usable for a new session.
        """
        nonlocal conn, session_id, loading
        assert conn is not None and checkpoint is not None
        old = str(checkpoint["session_id"])
        if not caps.get("loadSession"):
            sink.add("the agent cannot reload its earlier session (no loadSession); starting a new one")
            return False
        loading = True
        try:
            await conn.request("session/load", {
                "sessionId": old,
                "cwd": await session_cwd(),
                "mcpServers": session_mcp_servers(),
                "_meta": meta,
            }, timeout=900)
        except AcpMethodError as exc:
            logger.info("[step '%s'] agent '%s' could not reload session %s: %s", step_id, agent_def.id, old, exc)
            sink.add(f"earlier session could not be reloaded ({exc}); starting a new one")
            return False
        except Exception as exc:  # noqa: BLE001 — a hung or dropped load must not fail the step
            # The connection may be out of step (a timed-out load, a drop):
            # a new session goes on a fresh one.
            logger.warning("[step '%s'] agent '%s': reloading session %s failed: %s", step_id, agent_def.id, old, exc)
            sink.add(f"earlier session could not be reloaded ({type(exc).__name__}); starting a new one")
            loading = False
            await conn.close()
            conn = await open_connection()
            return False
        finally:
            loading = False
        session_id = old
        await apply_session_mode()
        await apply_config_options(strict=False)
        sink.add(f"▶ resumed the session that stopped on the usage limit ({old})")
        return True

    async def apply_config_options(*, strict: bool) -> None:
        """Set the agent's configured session options (agent_input.acp_config_options).

        strict (a new session, before its first prompt): a refused option fails
        the step. Otherwise (a reloaded session that is already working) it is
        logged and the session continues as it was.
        """
        assert conn is not None
        for config_id, value in config_options.items():
            try:
                await conn.request(
                    "session/set_config_option",
                    {"sessionId": session_id, "configId": config_id, "value": value},
                    timeout=120,
                )
            except Exception as exc:
                msg = (
                    f"[step '{step_id}'] the agent refused session option {config_id}={value!r} "
                    f"(agent_input.acp_config_options): {exc}"
                )
                if strict:
                    raise RuntimeError(msg) from exc
                logger.warning("%s; continuing the reloaded session unchanged", msg)
                sink.add(f"session option {config_id}={value!r} not applied: {exc}")

    async def apply_session_mode() -> None:
        """Put the session in the agent's configured mode (fails closed)."""
        if not session_mode:
            return
        assert conn is not None
        try:
            await conn.request("session/set_mode", {"sessionId": session_id, "modeId": session_mode}, timeout=120)
        except Exception as exc:
            raise RuntimeError(
                f"[step '{step_id}'] the agent could not be put in mode '{session_mode}' "
                f"(agent_input.acp_session_mode): {exc}"
            ) from exc

    try:
        if acp_state and acp_state.get("prompt_id") is not None and not acp_state.get("quota"):
            agent_url, token = acp_state.get("agent_url"), acp_state.get("token")
            session_id = acp_state["session_id"]
            prompt_id = acp_state["prompt_id"]
            conn = new_conn(acp_state["connection_id"], first_id=int(acp_state.get("next_id") or 1000))
            logger.info("[step '%s'] re-attaching to ACP connection %s", step_id, acp_state["connection_id"])
            # The turn is executing already: keep (or take back) its slot.
            await slot.acquire(force=True)
            # Replay from the start: the turn's text is rebuilt from its updates.
            await conn.connect(last_seq=0)
            track(conn)
            prompt_future = conn.expect(prompt_id)
        else:
            await slot.acquire()
            # The agent starts working now (after the queue, if any): the step's on_start_publish.
            await fire_agent_on_start()
            if runner is None:
                token = secrets.token_urlsafe(32)
                env = dict(agent_config.get("env_vars") or {})
                env["ACP_PROXY_TOKEN"] = token
                agent_url = await runtime.spawn(agent_def, step, run_id, callback_base_url, extra_env=env)
            conn = await open_connection()
            from app.application.agent_broker import (
                bind_agent_grants,
                materialize_grant,
                pod_binding,
                runner_binding,
                strip_raw_credentials,
            )

            _local_base = (getattr(settings, "agent_callback_url", None) or callback_base_url
                           or getattr(settings, "base_url", ""))
            if runner is not None:
                _cnf = runner_binding(runner)
                _base = getattr(settings, "base_url", "") or _local_base
            elif runtime is not None and hasattr(runtime, "_release_name"):
                _cnf = pod_binding(settings, getattr(runtime, "_namespace", None)
                                   or getattr(settings, "agent_namespace", ""),
                                   runtime._release_name(agent_def, run_id))
                _base = _local_base
            else:
                _cnf, _base = None, _local_base
            if agent_config.get("_broker"):
                agent_config = await materialize_grant(
                    agent_config, settings=settings, agent_id=agent_def.id, run_id=run_id,
                    scope=task_key, workflow_id=workflow_id, base_url=_base, cnf=_cnf,
                )
            agent_config = bind_agent_grants(agent_config, settings=settings, cnf=_cnf)
            carrier_meta = {**agent_config, "run_id": run_id, "task_id": task_key}
            if runner is not None:
                # A user's machine gets no carrier-side credentials: no step env,
                # no backend API keys, no tool secrets, no raw MCP tokens. A
                # brokered LLM grant (credentials pointing at carrier's proxy)
                # is all it may get.
                carrier_meta.pop("env_vars", None)
                from app.infrastructure.auth.agent_grant import looks_like_grant

                _creds = {
                    k: v for k, v in (carrier_meta.pop("credentials", None) or {}).items()
                    if "/llm-proxy/" in str(v) or looks_like_grant(str(v))
                }
                if _creds:
                    carrier_meta["credentials"] = _creds
                carrier_meta["mcp_servers"], _ = strip_raw_credentials(carrier_meta.get("mcp_servers") or [])
                carrier_meta["tools"] = [{**t, "env": {}} for t in carrier_meta.get("tools") or []]
            meta: dict[str, Any] = {"carrier": carrier_meta}
            if agent_config.get("system_prompt"):
                # claude-agent-acp's slot for a system prompt; others ignore it.
                meta["systemPrompt"] = {"type": "preset", "preset": "claude_code", "append": agent_config["system_prompt"]}
            if cc_options:
                meta["claudeCode"] = {"options": cc_options}
            reloaded = False
            if checkpoint is not None and checkpoint.get("session_id"):
                # Go on in the earlier attempt's session: it knows what it did.
                reloaded = await reload_checkpoint_session(meta)
            if not reloaded:
                new = await conn.request("session/new", {
                    "cwd": await session_cwd(),
                    "mcpServers": session_mcp_servers(),
                    "_meta": meta,
                }, timeout=900)
                session_id = new["sessionId"]
                await apply_session_mode()
                await apply_config_options(strict=True)
            if agent_task_repository is not None:
                await agent_task_repository.save_task({
                    "_id": task_key, "run_id": run_id, "step_id": step_id, "status": "working",
                    "input": input_data, "outputs": [],
                })
            if reloaded:
                await send_prompt(CONTINUE_PROMPT)
            else:
                first = build_prompt_text(input_data)
                if prompt_carries_system and agent_config.get("system_prompt"):
                    # For adapters that ignore _meta.systemPrompt: the role travels with the task.
                    first = f"## Your instructions\n{agent_config['system_prompt']}\n\n## Your task\n{first}"
                if checkpoint is not None:
                    first = f"{first}\n\n{resume_note(checkpoint)}"
                await send_prompt(first)

        while True:
            assert prompt_future is not None
            try:
                result = await _await_turn(conn, session_id, prompt_future, run_id, sink)
                break
            except AcpMethodError as exc:
                limit = classify_limit(str(exc), exc.data, rate_limit=sink.rate_limit, tz=agent_tz)
                if limit is None:
                    raise
                if limit.kind in ("quota_exhausted", "usage_limit"):
                    await give_up_quota(limit, exc)
                # What the agent said before the limit is progress, not the answer.
                _flush_text(sink, chunks)
                turn_text.clear()
                await backoff(limit)
                await resume_session()
                await send_prompt(CONTINUE_PROMPT)

        if runner is not None and runner_agent and await hub.active_limit(runner.id, runner_agent) is not None:
            # The agent answered: whatever limit it had is over.
            await hub.set_limit(runner.id, runner_agent, None)
        assert conn is not None
        final_text, meta_out = _turn_result(result, turn_text, chunks)

        # Messages that reached the agent while it worked are its next turns,
        # in the same session: it keeps everything it did so far.
        for _ in range(MAX_MESSAGE_TURNS):
            queued = agent_inbox.take_messages(run_id)
            if not queued:
                break
            sink.add(f"passing {len(queued)} message(s) from the orchestrator to the agent")
            turn_text.clear()
            follow = asyncio.ensure_future(conn.request("session/prompt", {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": message_prompt(queued)}],
            }))
            result = await _await_turn(conn, session_id, follow, run_id, sink)
            follow_text, follow_meta = _turn_result(result, turn_text, chunks)
            if follow_text:
                final_text = follow_text
            meta_out = _merge_meta(meta_out, follow_meta)

        # The output protocol was not met: ask once more in the same session.
        # An agent that already reported failure is not asked again: the nudge's
        # answer would replace the reply that says why.
        expected = list((step.get("output_mapping") or {}).keys())
        if (expected and final_text and not has_expected_fields(final_text, expected)
                and (result or {}).get("stopReason") == "end_turn"
                and not reports_failure(final_text)):
            sink.add("asking the agent for the structured output fields")
            turn_text.clear()
            nudge = await conn.request("session/prompt", {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": (
                    "Your answer did not include the required output. Reply with ONLY a JSON object "
                    f"with these fields: {', '.join(expected)}, step_status (\"ok\" or \"failed\") "
                    "and, when failed, step_error. No prose."
                )}],
            })
            nudge_text, nudge_meta = _turn_result(nudge, turn_text, chunks)
            if nudge_text:
                final_text = nudge_text
            meta_out = _merge_meta(meta_out, nudge_meta)

        await sink.flush()
        stop = (result or {}).get("stopReason")
        if stop == "cancelled":
            raise RuntimeError(f"[step '{step_id}'] agent turn was cancelled")
        if agent_task_repository is not None:
            await agent_task_repository.update_task(task_key, {"status": "finished"})
        if resume_checkpoint is not None:
            # Done: a later visit of this step must not take it for an interrupted one.
            await sink.set_state(quota_checkpoint_key(step_id), None)

        raw: dict[str, Any] = {"result": final_text or "(no output)"}
        if meta_out.get("usage"):
            raw["token_usage"] = meta_out["usage"]
        if meta_out.get("meta_usage"):
            raw["meta_token_usage"] = meta_out["meta_usage"]
        if meta_out.get("workspace_path"):
            raw["workspace_s3_path"] = meta_out["workspace_path"]
        elif workspace_uploaded and workspace_uri:
            raw["workspace_s3_path"] = workspace_uri
        if workspace_uri:
            # What carrier keeps of the agent's files: where the archive is
            # and which files this step changed in it.
            report: dict[str, Any] = {
                "path": workspace_uri,
                "uploaded": workspace_uploaded,
                "changes": {k: sorted(v) for k, v in workspace_changes.items()},
            }
            if workspace_restore:
                report["restore"] = workspace_restore
            if workspace_truncated:
                report["changes"]["truncated"] = True
            raw["workspace"] = report
        if stop in ("max_tokens", "max_turn_requests", "refusal"):
            raw["stop_reason"] = stop
        return raw
    except asyncio.CancelledError:
        if conn is not None and acp_state is None and session_id is not None:
            try:
                await asyncio.wait_for(conn.notify("session/cancel", {"sessionId": session_id}), 5)
            except Exception:
                pass
        raise
    except Exception as exc:
        from app.infrastructure.orchestration.usage_limits import UsageLimitError

        if agent_task_repository is not None and not isinstance(exc, UsageLimitError):  # that one is "limited"
            try:
                await agent_task_repository.update_task(task_key, {"status": "failed"})
            except Exception:
                pass
        raise
    finally:
        # First, before any await: a question answered from here on must not
        # take the slot back for a step that is ending.
        step_over.set()
        try:
            await sink.flush()
            if conn is not None:
                if conn.started:
                    try:
                        await asyncio.wait_for(conn.request("_proxy/shutdown", {}), 15)
                    except Exception:
                        pass
                await conn.close()
            if agent_url is not None and runner is None:
                await _terminate(runtime, agent_def, run_id, agent_url)
        finally:
            if runner is not None:
                for connection_id in tracked:
                    hub.untrack_connection(run_id, runner.id, connection_id)
            # Only once the agent is gone does the next run get its runtime.
            if slot.gated:
                await slot.release()
                await sink.set_state(f"_queue_wait_{step_id}", None)


def _merge_workspace_changes(acc: dict[str, set[str]], changes: dict[str, Any]) -> None:
    """Fold one turn's ``{added, modified, deleted}`` into the step's total.

    Net effect against the workspace the step started with: a file added and
    then edited is "added"; added and then deleted was never there; deleted
    and then written again is "modified".
    """
    for path in changes.get("added") or []:
        if path in acc["deleted"]:
            acc["deleted"].discard(path)
            acc["modified"].add(path)
        else:
            acc["added"].add(path)
    for path in changes.get("modified") or []:
        if path not in acc["added"]:
            acc["modified"].add(path)
    for path in changes.get("deleted") or []:
        if path in acc["added"]:
            acc["added"].discard(path)
        else:
            acc["modified"].discard(path)
            acc["deleted"].add(path)


def _session_cwd(agent_def: Any, runner: Any, run_id: str) -> str:
    """The session's working directory: ``agent_input.acp_cwd``, else on a runner
    a directory per run under the workspace it reported, else the pod's."""
    configured = (agent_def.agent_input or {}).get("acp_cwd")
    if configured:
        return configured
    if runner is None:
        return DEFAULT_CWD
    workspace = (runner.labels or {}).get("workspace")
    if not workspace:
        raise RuntimeError(
            f"machine '{runner.name}' did not report a workspace (acp-web-proxy older than 0.2?); "
            "set agent_input.acp_cwd on the agent to a directory on that machine"
        )
    sep = "\\" if runner.os == "win32" else "/"
    return workspace.rstrip("/\\") + sep + re.sub(r"[^A-Za-z0-9_.-]", "_", run_id)


def _utcnow() -> datetime:
    return datetime.now(timezone.utc)


def _iso(value: datetime) -> str:
    return value.astimezone(timezone.utc).isoformat()


def _limit_words(kind: str) -> str:
    return {
        "usage_limit": "usage limit reached",
        "rate_limited": "rate limited",
        "overloaded": "provider overloaded",
        "quota_exhausted": "account out of credits",
    }.get(kind, kind)


async def _terminate(runtime: Any, agent_def: Any, run_id: str, agent_url: str) -> None:
    try:
        if hasattr(runtime, "terminate_by_run_id"):
            await runtime.terminate_by_run_id(agent_def, run_id)
        else:
            await runtime.terminate(agent_url)
    except Exception:
        logger.warning("failed to terminate ACP agent at %s", agent_url, exc_info=True)


# ─── progress lines for tool calls ───────────────────────────────────────────

TOOL_SUMMARY_MAX = 160
TOOL_TITLE_MAX = 200
TOOL_ERROR_MAX = 200
_PATH_KEYS = ("file_path", "path", "abs_path", "notebook_path", "filePath", "absolute_path")
_COMMAND_KEYS = ("command", "cmd")
_SECRET_NAME = r"[A-Za-z0-9_.-]*(?:token|secret|passw(?:or)?d|passwd|api[_-]?key|apikey|private[_-]?key|credentials?|authorization)[A-Za-z0-9_.-]*"
_SECRET_ASSIGN = re.compile(
    r"(?i)(\b" + _SECRET_NAME + r"""\s*[=:]\s*|--""" + _SECRET_NAME + r"""[ =])("[^"]*"|'[^']*'|[^\s"',;&|]+)"""
)
_AUTH_HEADER = re.compile(r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=\-]{8,}")
_URL_USERINFO = re.compile(r"(?i)\b([a-z][a-z0-9+.\-]*://)[^/\s:@]+:[^/\s@]+@")


def _redact_progress(text: str) -> str:
    """*text* safe for run state: known credential shapes, secret-named
    assignments/flags, auth headers and URL passwords replaced."""
    text = redact_url_params(redact_text(text))
    text = _AUTH_HEADER.sub(lambda m: m.group(1) + " " + REDACTED, text)
    text = _SECRET_ASSIGN.sub(lambda m: m.group(1) + REDACTED, text)
    return _URL_USERINFO.sub(lambda m: m.group(1) + REDACTED + "@", text)


def _clip(text: str, limit: int) -> str:
    text = " ".join(text.split())
    return text if len(text) <= limit else text[: limit - 1] + "…"


def _one_line(value: Any) -> str:
    text = str(value).strip()
    return text.splitlines()[0] if text else ""


def _tool_input_summary(kind: Any, raw_input: Any, title: str = "") -> str | None:
    """A short, redacted, one-line summary of a tool call's input, or None.

    Terminal: the command (else its description). File tools: the path.
    Anything else: ``key=value`` of the first few scalar arguments. Skipped
    when the title already says it (Claude Code titles a command `` `cmd` ``).
    """
    if not isinstance(raw_input, dict) or not raw_input:
        return None
    summary = ""
    for key in _COMMAND_KEYS:
        if isinstance(raw_input.get(key), (str, list)) and raw_input[key]:
            cmd = raw_input[key]
            summary = " ".join(map(str, cmd)) if isinstance(cmd, list) else cmd
            break
    if not summary and str(kind or "") == "execute" and isinstance(raw_input.get("description"), str):
        summary = raw_input["description"]
    if not summary:
        for key in _PATH_KEYS:
            if isinstance(raw_input.get(key), str) and raw_input[key]:
                summary = raw_input[key]
                break
    if not summary:
        parts = []
        for key, value in raw_input.items():
            if isinstance(value, (str, int, float, bool)) and value != "":
                parts.append(f"{key}={_clip(_one_line(value), 60)}")
            if len(parts) == 3:
                break
        summary = " ".join(parts)
    # Redact before clipping, so a clipped secret cannot slip past a pattern.
    summary = _clip(_redact_progress(summary), TOOL_SUMMARY_MAX)
    if not summary or re.search(r"(^|[\s`])" + re.escape(summary) + r"($|[\s`])", " ".join(_redact_progress(title).split())):
        return None
    return summary


def _tool_line(title: str, summary: str | None) -> str:
    return f"🔧 {title}" + (f": {summary}" if summary else "")


def _failure_text(content: Any) -> str:
    """The first line of a failed tool call's text content, redacted and clipped."""
    blocks = content if isinstance(content, list) else [content] if content else []
    for block in blocks:
        if not isinstance(block, dict):
            continue
        inner = block.get("content") if block.get("type") == "content" else block
        if isinstance(inner, dict) and inner.get("type") == "text":
            for line in str(inner.get("text") or "").splitlines():
                if line.strip():
                    return _clip(_redact_progress(line.strip()), TOOL_ERROR_MAX)
    return ""


def _apply_update(update: dict[str, Any], sink: _ProgressSink, chunks: list[str], turn_text: list[str]) -> None:
    kind = update.get("sessionUpdate")
    if kind == "agent_message_chunk":
        content = update.get("content") or {}
        if content.get("type") == "text":
            text = content.get("text") or ""
            chunks.append(text)
            turn_text.append(text)
    elif kind == "agent_thought_chunk":
        return
    elif kind == "tool_call":
        # A new tool call ends the current stretch of assistant text: surface it.
        _flush_text(sink, turn_text_holder=chunks)
        call_id = str(update.get("toolCallId") or "")
        title = str(update.get("title") or update.get("kind") or "tool")
        server = ((update.get("_meta") or {}).get("carrier") or {}).get("mcp_server")
        sink.active_tools[call_id] = server or title.split(" ")[0]
        sink.tool_titles[call_id] = _clip(_redact_progress(title), TOOL_TITLE_MAX)
        summary = _tool_input_summary(update.get("kind"), update.get("rawInput"), title)
        if summary is not None:
            sink.tool_detailed.add(call_id)
        sink.add(_tool_line(sink.tool_titles[call_id], summary))
    elif kind == "tool_call_update":
        status = update.get("status")
        call_id = str(update.get("toolCallId") or "")
        previous = sink.tool_titles.get(call_id)
        if update.get("title"):
            sink.tool_titles[call_id] = _clip(_redact_progress(str(update["title"])), TOOL_TITLE_MAX)
        title = sink.tool_titles.get(call_id) or "tool"
        if call_id not in sink.tool_detailed and (update.get("rawInput") or title != previous):
            # The input arrived after the tool_call (Claude Code streams it):
            # show the call again, now with what it runs.
            summary = _tool_input_summary(update.get("kind"), update.get("rawInput"), title)
            if summary is not None or (previous is not None and title != previous):
                sink.tool_detailed.add(call_id)
                sink.add(_tool_line(title, summary))
        if status in ("completed", "failed"):
            sink.active_tools.pop(call_id, None)
            sink.tool_titles.pop(call_id, None)
            sink.tool_detailed.discard(call_id)
            if status == "failed":
                error = _failure_text(update.get("content"))
                sink.add(f"⚠️ tool failed: {title}" + (f" — {error}" if error else ""))
    elif kind == "plan":
        entries = update.get("entries") or []
        lines = [f"- [{e.get('status', '')}] {e.get('content', '')}" for e in entries]
        if lines:
            sink.add("plan:\n" + "\n".join(lines))
    elif kind == "usage_update":
        sink.context_usage = {"used": update.get("used"), "size": update.get("size"), "cost": update.get("cost")}
        rate_limit = (update.get("_meta") or {}).get("_claude/rateLimit")
        if isinstance(rate_limit, dict):
            sink.rate_limit = rate_limit


def _flush_text(sink: _ProgressSink, turn_text_holder: list[str]) -> None:
    text = "".join(turn_text_holder).strip()
    turn_text_holder.clear()
    if text:
        sink.add(text if len(text) <= 500 else text[:500] + "…")


def _turn_result(result: Any, turn_text: list[str], chunks: list[str]) -> tuple[str, dict[str, Any]]:
    meta = (((result or {}).get("_meta") or {}).get("carrier") or {}) if isinstance(result, dict) else {}
    usage = meta.get("usage") or (result or {}).get("usage") if isinstance(result, dict) else None
    if usage and "total_tokens" not in usage and ("inputTokens" in usage or "input_tokens" in usage):
        i = usage.get("input_tokens", usage.get("inputTokens", 0)) or 0
        o = usage.get("output_tokens", usage.get("outputTokens", 0)) or 0
        usage = {"input_tokens": i, "output_tokens": o, "total_tokens": i + o}
    # The answer is what the agent said after its last tool call; fall back to
    # the whole turn when the turn ended on a tool call.
    tail = "".join(chunks).strip()
    text = meta.get("final_text") or tail or "".join(turn_text).strip()
    turn_text.clear()
    chunks.clear()
    return text, {"usage": usage, "meta_usage": meta.get("meta_usage"), "workspace_path": meta.get("workspace_path")}


def _merge_meta(a: dict[str, Any], b: dict[str, Any]) -> dict[str, Any]:
    out = dict(a)
    for key in ("usage", "meta_usage"):
        if a.get(key) and b.get(key):
            out[key] = {k: (a[key].get(k, 0) or 0) + (b[key].get(k, 0) or 0) for k in set(a[key]) | set(b[key])}
        elif b.get(key):
            out[key] = b[key]
    if b.get("workspace_path"):
        out["workspace_path"] = b["workspace_path"]
    return out


MAX_MESSAGE_TURNS = 10


def message_prompt(queued: list[dict[str, Any]]) -> str:
    lines = "\n\n".join(m["text"] for m in queued)
    return (
        f"Message from the orchestrator:\n{lines}\n\n"
        "Take it into account and continue the task. End with the required output, as before."
    )


async def _await_turn(conn: Any, session_id: str, turn: "asyncio.Future", run_id: str, sink: "_ProgressSink") -> Any:
    """Wait for a prompt turn; an urgent message cancels it so the next turn can carry the message."""
    while True:
        if agent_inbox.has_urgent_message(run_id) and not turn.done():
            sink.add("urgent message from the orchestrator: interrupting the current turn")
            try:
                await asyncio.wait_for(conn.notify("session/cancel", {"sessionId": session_id}), 5)
            except Exception:
                logger.debug("session/cancel failed", exc_info=True)
            result = await turn
            return {**(result or {}), "stopReason": "end_turn"} if (result or {}).get("stopReason") == "cancelled" else result
        waiter = asyncio.ensure_future(agent_inbox.message_event(run_id).wait())
        try:
            await asyncio.wait({turn, waiter}, return_when=asyncio.FIRST_COMPLETED)
        finally:
            waiter.cancel()
        if turn.done():
            return turn.result()
        if not agent_inbox.has_urgent_message(run_id):
            # A queued (not urgent) message: it waits for the turn to end.
            await turn
            return turn.result()


async def _notify_slack(run_repository: Any, run_id: str, question: str) -> None:
    try:
        from app.core.config import get_settings
        from app.infrastructure.notifications.webhook_notifier import post_slack_ask_context

        s = get_settings()
        if s.slack_bot_token and s.slack_approvals_channel and run_repository is not None:
            run = await run_repository.get(run_id)
            await post_slack_ask_context(s.slack_bot_token, s.slack_approvals_channel, [question], run_id, (run.state if run else {}) or {})
    except Exception:
        logger.debug("slack notification for ACP question failed", exc_info=True)


async def _ask_human(run_repository: Any, run_id: str, question: str, options: Any) -> str | None:
    """Surface an agent's free-text question the way /agent/question does, and wait.

    The answer arrives through POST /runs/{id}/agent/reply, which wakes the
    in-process event and also writes ``_pending_answer`` on the run — polled
    here so a reply handled by another replica is seen too.
    """
    from app.api.routes import agent_callbacks as cb

    opts = options if isinstance(options, list) else None
    cb._questions[run_id] = {"question": question, "options": opts}
    event = cb._get_or_create_event(run_id)
    event.clear()
    cb._answers.pop(run_id, None)
    if run_repository is not None:
        run = await run_repository.get(run_id)
        if run is not None:
            run.state = {k: v for k, v in (run.state or {}).items() if k != "_pending_answer"}
            run.state["_pending_question"] = {"question": question, "options": opts}
            run.touch()
            await run_repository.update(run)
    routed = False
    if run_repository is not None:
        # A dynamic-workflow job: its meta-agent answers (or asks a human itself).
        run = await run_repository.get(run_id)
        if run is not None and run.kind == "job" and run.parent_run_id:
            from app.infrastructure.orchestration.dynamic.hub import route_live_question

            routed = route_live_question(run.parent_run_id, run_id, question)
    if not routed:
        await _notify_slack(run_repository, run_id, question)

    deadline = time.monotonic() + ANSWER_TIMEOUT_S
    while time.monotonic() < deadline:
        try:
            await asyncio.wait_for(event.wait(), timeout=3)
        except asyncio.TimeoutError:
            pass
        answer = cb._answers.pop(run_id, None)
        if answer is None and run_repository is not None:
            run = await run_repository.get(run_id)
            if run is not None and (run.state or {}).get("_pending_answer") is not None:
                answer = str(run.state["_pending_answer"])
        if answer is not None:
            if run_repository is not None:
                run = await run_repository.get(run_id)
                if run is not None:
                    run.state = {k: v for k, v in (run.state or {}).items() if k not in ("_pending_answer", "_pending_question")}
                    run.touch()
                    await run_repository.update(run)
            cb._questions.pop(run_id, None)
            return answer
    return None
