from __future__ import annotations

import asyncio
import logging
import os
from datetime import datetime, timezone
from typing import Any, Literal
from uuid import uuid4

from fastapi import APIRouter, BackgroundTasks, Depends, HTTPException, Query, Request
from pydantic import BaseModel, Field

from app.api.dependencies import get_container
from app.application.script_capture import capture_inline_scripts
from app.domain.models.ownership import Visibility
from app.api.routes.grants import add_grant_routes, present_sharing
from app.application.visibility import (
    can_see,
    ensure_run_visible,
    hidden_workflow_ids,
    ownership_fields,
    visibility_kwargs,
    workflow_grant,
)
from app.application.step_normalization import declared_edges, implicit_edges, normalize_edges
from app.application import run_control
# _config is defined in run_control (the shared run-control layer); imported here
# rather than duplicated. The dependency direction is workflows -> run_control.
from app.application.run_control import (
    RunControlError,
    WorkflowDisabledError,
    _config,
    ensure_workflow_enabled,
)
from app.core.container import ApplicationContainer
from app.domain.models.graph_run import GraphRun, run_outcome
from app.domain.models.brain_access import BrainAccess
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.config.graph_loader import build_runner_from_definition
from app.infrastructure.orchestration.usage_limits import QuotaParked
from app.infrastructure.orchestration.yaml_graph import (
    UpstreamStepFailedError,
    YamlGraphRunner,
    fail_run_ending_on_failed_step,
    merge_out_of_band_state,
    park_run,
    soft_failure_of,
)
from app.infrastructure.orchestration import step_outputs as _step_outputs
from app.infrastructure.orchestration.on_finish import run_on_finish
from app.infrastructure.orchestration.step_outputs import (
    resolve_for_display,
    step_input_snapshot,
)
from app.infrastructure.tracing.callback_handler import RunTraceAccumulator

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/workflows", tags=["workflows"])

_STEP_TYPE_MAP: dict[str, str] = {
    "llm": "llm",
    "mcp": "fetch",
    "human_approval": "approval",
    "execute": "execute",
    "workflow": "workflow",
    "cron": "cron",
    "http": "http",
    "pubsub": "pubsub",
    "sentry_trigger": "sentry_trigger",
    "github_trigger": "github_trigger",
    "sentry": "sentry",
    "github": "github",
    "langgraph-agent": "agent",
    "claude-agent": "agent",
}


# ─── Request / response models ────────────────────────────────────────────────

class RunRequest(BaseModel):
    workflow_id: str
    user_request: str
    session_id: str | None = None
    user_id: str | None = None
    metadata: dict | None = None


class ApproveRequest(BaseModel):
    corrections: dict[str, Any] | None = None


class RejectRequest(BaseModel):
    reason: str | None = None


class WorkflowDefinitionRequest(BaseModel):
    id: str
    name: str = ""
    description: str = ""
    steps: list[dict[str, Any]] = []
    # Clean-up steps run once when a run ends (docs/workflows.md#on_finish).
    on_finish: list[dict[str, Any]] = []
    ui: dict[str, Any] = Field(default_factory=dict)
    use_meta_llm: bool = True
    fail_on_quota: bool = True
    use_storage: bool = False
    # Shared company memory ceiling for this workflow's agent steps.
    brain_access: BrainAccess = "none"
    # Extra gbrain slug prefixes the agents may write under (bounded by the
    # operator allowlist GBRAIN_WRITE_PREFIXES_ALLOWED at run time).
    brain_write_prefixes: list[str] = []
    enabled: bool = True
    # None = the default: private when a user creates it, public without auth.
    visibility: Visibility | None = None
    # With visibility "team": which team. Omitted = the caller's own (a
    # super admin may name any team; anyone else only their own).
    team_id: str | None = None


class WorkflowDefinitionUpdateRequest(BaseModel):
    name: str = ""
    description: str = ""
    steps: list[dict[str, Any]] = []
    # None keeps the stored on_finish steps; [] removes them.
    on_finish: list[dict[str, Any]] | None = None
    ui: dict[str, Any] = Field(default_factory=dict)
    # None (field omitted) keeps the stored value for every flag below, so a
    # client that predates a flag cannot silently reset it by PUTting a full
    # definition. There is no partial-update route — PUT replaces the whole
    # definition — so a hand-assembled payload that forgets one field would
    # otherwise turn that feature off behind the user's back. That is not
    # hypothetical: the UI's update call omitted `use_storage`, so every save
    # from the editor switched a workflow's storage back off, and the checkbox
    # appeared not to stick.
    use_meta_llm: bool | None = None
    fail_on_quota: bool | None = None
    use_storage: bool | None = None
    brain_access: BrainAccess | None = None
    brain_write_prefixes: list[str] | None = None
    enabled: bool | None = None
    visibility: Visibility | None = None
    # With visibility "team": which team. Omitted = the caller's own (a
    # super admin may name any team; anyone else only their own).
    team_id: str | None = None


def _guard_on_finish(workflow_id: str, steps: list[dict[str, Any]], on_finish: list[dict[str, Any]]) -> None:
    """422 on an ``on_finish`` section the runner would refuse to load."""
    from app.infrastructure.orchestration.on_finish import OnFinishConfigError, validate_on_finish

    try:
        validate_on_finish(on_finish, workflow_id, {str(s.get("id")) for s in steps if isinstance(s, dict)})
    except OnFinishConfigError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc


def _validated_brain_write_prefixes(prefixes: list[str]) -> list[str]:
    """Normalize ``brain_write_prefixes`` or answer 422 on an unsafe entry."""
    from app.application.management_tools import _parse_brain_write_prefixes

    parsed, err = _parse_brain_write_prefixes(prefixes)
    if err:
        raise HTTPException(status_code=422, detail=err)
    return parsed or []


class RestartFromStepRequest(BaseModel):
    step_id: str


# ─── Helpers ──────────────────────────────────────────────────────────────────

def _langgraph_status(snap, runner: "YamlGraphRunner | None" = None) -> str:
    if not snap.next:
        return "completed"
    # ask_context interrupts always require user input regardless of step type
    for task in getattr(snap, "tasks", ()):
        for intr in getattr(task, "interrupts", ()):
            if isinstance(intr.value, dict) and intr.value.get("type") == "ask_context":
                return "waiting_approval"
    for intr in getattr(snap, "interrupts", ()):
        if isinstance(intr.value, dict) and intr.value.get("type") == "ask_context":
            return "waiting_approval"
    if runner is not None:
        current_step_id = snap.next[0]
        step_def = next((s for s in runner.steps if s["id"] == current_step_id), None)
        if step_def and step_def.get("type") in ("langgraph-agent", "claude-agent"):
            return "waiting_agent"
    return "waiting_approval"


def _require_backend(container: ApplicationContainer) -> None:
    if container.workflow_backend is None:
        raise HTTPException(status_code=501, detail="Workflow backend not configured")


_PASS_THROUGH_TYPES = frozenset({"parallel", "join", "switch", "proceed_or"})


def _status_reason(step: dict, status: str, error: Any) -> str | None:
    if status == "failed":
        return str(error) if error else "failed (no error was recorded)"
    if status == "skipped":
        if step.get("type") in _PASS_THROUGH_TYPES:
            return None
        if step.get("when"):
            return f"skipped: when '{step['when']}' was falsy"
        return "skipped: the step returned nothing"
    return None


def _build_steps(raw_steps: list, run: GraphRun) -> list[dict]:
    run_error = (run.state or {}).get("error") if run.status == "failed" else None
    result = []
    for s in raw_steps:
        sid = s["id"]
        step_out = run.step_outputs.get(sid) or {}
        is_failed = run.step_statuses.get(sid) == "failed"
        # Prefer the step-level error captured in step_outputs over the run-level
        # error — a step may fail mid-run before the overall run is marked failed,
        # so run_error would be None even though step_out["error"] has the message.
        # Also use _meta_llm_rejection as error when present — it's a cleaner
        # human-readable string without the [step '...'] prefix noise.
        _soft = soft_failure_of(step_out, sid)
        _raw_err = step_out.get("_meta_llm_rejection") or step_out.get("error") or _soft or run_error
        step_error = _raw_err if is_failed else None
        status = run.step_statuses.get(sid, "pending")
        # Strip internal sentinel keys from the output exposed to the UI.
        display_out = (
            {k: v for k, v in step_out.items()
             if not k.startswith("__") and not k.startswith("_combined_")}
            if step_out else step_out
        ) or None
        entry: dict[str, Any] = {
            "id": sid,
            "type": _STEP_TYPE_MAP.get(s.get("type", "llm"), s.get("type", "llm")),
            "name": s.get("name", sid),
            "status": status,
            "input": run.step_inputs.get(sid),
            "output": display_out,
            "summary": step_out.get("summary"),
            "error": step_error,
            # Why the step ended as it did, for any status but a clean finish:
            # the error of a failed step, the falsy guard of a skipped one.
            "status_reason": _status_reason(s, status, step_error),
        }
        # combined_datasource: the per-part trace (status, timing, records).
        combined = step_out.get(f"_combined_{sid}") if isinstance(step_out, dict) else None
        if isinstance(combined, dict):
            entry["parts"] = combined.get("parts") or []
            entry["output_part"] = combined.get("output_part")
        result.append(entry)
    return result


def output_download_path(run_id: str, ref: dict) -> str:
    """API-root-relative download path of a stored step output file."""
    name = str(ref.get("key") or "").rsplit("/", 1)[-1]
    return f"/runs/{run_id}/outputs/{name}"


async def _resolve_refs_for_display(
    run: GraphRun, steps: list[dict], state: Any, output_store: Any, budget_bytes: int,
) -> Any:
    """Resolve stored-output references in a run response, within a budget.

    The UI renders step outputs and state as JSON; a reference would show as
    a stub. Small outputs are resolved inline (outputs first -- they are what
    the run view shows), and anything past the budget stays a reference with a
    ``download_url`` to the file.
    """
    budget = [max(0, int(budget_bytes))]
    url = lambda ref: output_download_path(run.id, ref)  # noqa: E731
    for st in steps:
        st["output"] = await resolve_for_display(output_store, st.get("output"), budget=budget, download_url=url)
    for st in steps:
        st["input"] = await resolve_for_display(output_store, st.get("input"), budget=budget, download_url=url)
    return await resolve_for_display(output_store, state, budget=budget, download_url=url)


async def _steps_from_definition(
    run: GraphRun,
    runner: YamlGraphRunner | None,
    container: "ApplicationContainer | None" = None,
) -> tuple[str, list[dict]]:
    """Return (workflow_name, steps_list) for a run response.

    Priority:
    1. Live runner (still in memory with step definitions).
    2. Definition snapshot stored in the run at start time.
    3. Workflow backend lookup (for old runs where snapshot is absent).
    4. Fallback: empty steps with graph_id as name.
    """
    if runner is not None:
        return runner.name, _build_steps(runner.steps, run)

    if run.workflow_definition:
        raw = run.workflow_definition
        raw_name: str = raw.get("name") or ""
        name = raw_name or raw["id"].replace("-", " ").replace("_", " ").title()
        return name, _build_steps(raw.get("steps", []), run)

    if container is not None and container.workflow_backend is not None:
        defn = await container.workflow_backend.get(run.graph_id)
        if defn is not None:
            return defn.name or run.graph_id, _build_steps(defn.steps, run)

    return run.graph_id, []


def _get_runner_for_run(run: GraphRun, container: ApplicationContainer) -> YamlGraphRunner | None:
    """Return the runner for an existing run.

    Checks live_runners first (in-flight run with its original definition),
    then falls back to the registry only when no definition snapshot exists.
    When a snapshot is stored we skip the registry fallback so that a newer
    definition (updated after the run started) does not leak into the response.
    """
    runner = container.live_runners.get(run.id)
    if runner is not None:
        return runner
    if run.workflow_definition is None:
        return container.yaml_graph_registry.get(run.graph_id)
    return None


async def _get_interrupt_payload(runner: YamlGraphRunner | None, run: GraphRun) -> dict:
    """Extract the rendered interrupt payload from the paused LangGraph snapshot."""
    if run.status not in ("waiting_approval", "waiting_agent"):
        return {}
    # Primary: use the __interrupt__ chunk persisted to step_outputs during streaming
    raw = (run.step_outputs or {}).get("__interrupt__")
    if isinstance(raw, list):
        for item in raw:
            if isinstance(item, dict) and isinstance(item.get("value"), dict):
                return item["value"]
    # Fallback: query the MongoDB checkpoint (covers cases where step_outputs is absent)
    if runner is not None:
        try:
            snap = await runner.graph.aget_state(_config(run.id))
            for task in snap.tasks:
                for intr in task.interrupts:
                    if isinstance(intr.value, dict):
                        return intr.value
            for intr in getattr(snap, "interrupts", ()):
                if isinstance(intr.value, dict):
                    return intr.value
        except Exception:
            logger.exception("run %s: failed to read interrupt from checkpoint", run.id)
    return {}


def _pause_of(run: GraphRun) -> dict[str, Any] | None:
    """The run's usage-limit pause (set while it waits in a runtime's quota queue)."""
    if run.pause is not None:
        return run.pause.model_dump(mode="json")
    return None


async def _run_response(
    run: GraphRun,
    runner: YamlGraphRunner | None = None,
    partial: bool = False,
    run_repository: Any = None,
    output_store: Any = None,
    display_budget_bytes: int = 2 * 1024 * 1024,
) -> dict:
    """Build the run payload the API answers with.

    ``partial`` marks a row the list endpoint built from a projected document:
    identity, status and per-step status are real, the per-step inputs,
    outputs and state are empty because they were never read. Clients that
    render a run in full re-read it by id.
    """
    workflow_name, steps = await _steps_from_definition(run, runner)
    intermediate_outputs: Any = run.state
    if output_store is not None and not partial:
        intermediate_outputs = await _resolve_refs_for_display(
            run, steps, run.state, output_store, display_budget_bytes,
        )
    interrupt_payload = await _get_interrupt_payload(runner, run)
    dynamic_jobs: dict = {}
    if run.dynamic and not partial and run_repository is not None:
        from app.infrastructure.orchestration.dynamic.node import child_summaries
        dynamic_jobs = await child_summaries(run_repository, run.id)
    snapshot = run.workflow_definition or {}
    # Only a running run can be paused (a stale pause of an ended run is not shown).
    pause = _pause_of(run) if run.status in ("running", "waiting_quota") else None
    return {
        "id": run.id,
        "workflow_id": run.graph_id,
        "workflow_name": workflow_name,
        # Set on an integration's workflows (its defaults and their copies):
        # the UI sets carrier's own workflows apart from users'.
        "workflow_integration": snapshot.get("integration"),
        "workflow_managed_by": snapshot.get("managed_by"),
        "user_request": run.user_request,
        "status": run.status,
        # A completed run whose steps failed (ignore_errors) is not a clean
        # success: outcome says which, failed_steps says where.
        "outcome": run_outcome(run),
        "failed_steps": [sid for sid, st in (run.step_statuses or {}).items() if st == "failed"],
        "current_step": run.current_step,
        "steps": steps,
        "approval_status": "pending" if run.status == "waiting_approval" else "not_required",
        "approval_gates": [],
        "plan": None,
        "tool_call_results": [],
        "llm_agent_results": [],
        "action_results": [],
        "execution_results": [],
        "intermediate_outputs": intermediate_outputs,
        "interrupt_payload": interrupt_payload,
        "pending_question": (run.state or {}).get("_pending_question"),
        "waiting_transition": (
            run.waiting_transition.model_dump(mode="json")
            if run.waiting_transition is not None
            else None
        ),
        # A step (or dynamic jobs) waiting out a runtime's usage limit: the run
        # stays "running"; the UI shows "paused until <resume_at> (usage limit)".
        "pause": pause,
        "pending_reason": pause["reason"] if pause is not None else None,
        "resume_at": pause["resume_at"] if pause is not None else None,
        "error": run.state.get("error") if run.status == "failed" else None,
        "metadata": {},
        "created_at": run.created_at.isoformat(),
        "updated_at": run.updated_at.isoformat(),
        "partial": partial,
        "kind": run.kind,
        "parent_run_id": run.parent_run_id,
        # Dynamic steps: the agent DAG (jobs, attempts, decisions) per step,
        # and a live summary of each attempt's child run by child run id.
        "dynamic": run.dynamic or {},
        "dynamic_jobs": dynamic_jobs,
    }


def _init_step_statuses(runner: YamlGraphRunner) -> dict[str, str]:
    return {s["id"]: "pending" for s in runner.steps}


def _step_status_for_output(
    node_name: str, output: dict, runner: YamlGraphRunner | None = None,
    run: GraphRun | None = None,
) -> str:
    from app.infrastructure.orchestration.yaml_graph import step_status_from_output

    step = None
    if runner is not None:
        step = next((s for s in runner.steps if s["id"] == node_name), None)
    return step_status_from_output(
        node_name, output,
        step_type=(step or {}).get("type"),
        # "running" was published from inside the node, so it is the evidence
        # that the body ran rather than being skipped by a `when` guard.
        ran=bool(run is not None and run.step_statuses.get(node_name) == "running"),
    )


async def _stream_graph(
    runner: YamlGraphRunner,
    run: GraphRun,
    container: ApplicationContainer,
    input_value: Any,
    base_url: str | None = None,
) -> None:
    """Stream graph execution, updating step statuses in DB after each node.

    Executes only while this replica holds the run's lease, as
    ``stream_graph_to_pause`` does. Without it a run started, resumed, retried
    or restarted from here had no owner, and once it went a minute without a
    write the takeover sweeper "recovered" it while it still ran: a second
    execution, with the first one's agents cut off from their credentials.
    """
    from app.application.run_ownership import resolve_ownership
    from app.domain.exceptions import RunBusyError, RunOwnershipLostError

    ownership = resolve_ownership(runner)
    if ownership is None:
        await _stream_graph_unheld(runner, run, container, input_value, base_url)
        return
    try:
        async with ownership.hold(run):
            await _stream_graph_unheld(runner, run, container, input_value, base_url)
    except RunBusyError as exc:
        logger.warning("%s", exc)
    except RunOwnershipLostError as exc:
        logger.warning("%s", exc)


async def _stream_graph_unheld(
    runner: YamlGraphRunner,
    run: GraphRun,
    container: ApplicationContainer,
    input_value: Any,
    base_url: str | None = None,
) -> None:
    step_ids = [s["id"] for s in runner.steps]

    # Bind this run to the runner so node-body helpers
    # (`_wrap_with_status_running`, `_save_conv_id`) write through to the
    # *current* run. Without this binding, those helpers reused whatever
    # run reference was last set on the runner — typically a stale one
    # left behind by `stream_graph_to_pause` during the post-restart
    # recovery path — and their saves would clobber the live run with
    # the stale state (e.g. flipping status back to waiting_approval
    # mid-stream after the user had already approved).
    runner._current_run = run
    runner._current_run_repository = container.run_repository

    if isinstance(input_value, dict):
        current_state: dict = dict(input_value)
    else:
        try:
            snap = await runner.graph.aget_state(_config(run.id))
            current_state = dict(snap.values) if snap.values else {}
        except Exception:
            current_state = {}

    # Set up local trace accumulator (works regardless of LangSmith configuration)
    trace_accumulator = RunTraceAccumulator()
    stream_started_at = datetime.now(timezone.utc)

    # Build a streaming config that includes our trace callback
    stream_config = {
        **_config(run.id),
        "callbacks": [trace_accumulator],
    }

    def _persist_trace(extra_errors: list[str] | None = None) -> None:
        elapsed = (datetime.now(timezone.utc) - stream_started_at).total_seconds() * 1000
        td = trace_accumulator.to_trace_data(latency_ms=elapsed)
        if extra_errors:
            td["errors"].extend(extra_errors)
        run.trace_data = td

    # Track the last node fully handled in this call to identify the failing step precisely.
    last_processed: str | None = None
    try:
        async for chunk in runner.graph.astream(
            input_value, stream_config, stream_mode="updates",
        ):
            for node_name, output in chunk.items():
                if node_name in ("__start__", "__end__"):
                    continue
                status = _step_status_for_output(node_name, output, runner, run)
                run.step_inputs[node_name] = step_input_snapshot(
                    runner.step_by_id(node_name), current_state
                )
                run.step_statuses[node_name] = status
                run.current_step = node_name
                if output:
                    run.step_outputs[node_name] = _step_outputs.step_output_record(output)
                    if isinstance(output, dict):
                        current_state.update(output)
                logger.info("run %s: step '%s' → %s", run.id, node_name, status)
                last_processed = node_name
                # Persist partial trace data after each step so polling clients
                # see live data during execution.
                _persist_trace()
                _fresh = await container.run_repository.get(run.id)
                _fresh_state = getattr(_fresh, "state", None)
                if not isinstance(_fresh_state, dict):
                    _fresh_state = run.state if isinstance(run.state, dict) else {}
                run.state = _fresh_state
                run.touch()
                await container.run_repository.update(run)
    except QuotaParked as parked:
        _persist_trace()
        await park_run(runner, run, container.run_repository, parked)
        return
    except Exception as exc:
        if isinstance(exc, UpstreamStepFailedError):
            logger.warning("run %s: %s", run.id, exc)
            error_msg = exc.reason
        else:
            logger.exception("run %s: graph execution failed", run.id)
            error_msg = str(exc)
        # Attribute the failure only to a step we can identify with confidence:
        # one currently "running" (its wrapper marked it so before raising) or
        # one tagged via the __failed_step__ sentinel. Anything else (e.g. a
        # framework-level recursion limit) leaves step_statuses untouched —
        # promoting the next forward step to "failed" misleads the UI when
        # the failure was inside a retry loop, not on a yet-to-run node.
        running_sid = next(
            (sid for sid, st in run.step_statuses.items() if st == "running"),
            None,
        )
        if running_sid is not None:
            run.step_inputs[running_sid] = step_input_snapshot(
                runner.step_by_id(running_sid), current_state
            )
            run.step_statuses[running_sid] = "failed"
        else:
            failed_sid = current_state.get("__failed_step__") if isinstance(current_state, dict) else None
            if isinstance(failed_sid, str) and failed_sid in run.step_statuses:
                run.step_inputs[failed_sid] = step_input_snapshot(
                    runner.step_by_id(failed_sid), current_state
                )
                run.step_statuses[failed_sid] = "failed"
        run.status = "failed"
        # Preserve accumulated step outputs so retry can recover OpenHands conv IDs
        # and other intermediate state without needing to re-run completed steps.
        # Re-fetch first: a concurrent progress callback (e.g. agent_progress)
        # may have written out-of-band Mongo-only keys (_agent_progress_*) to
        # this run since we last read it — a wholesale overwrite here would
        # silently wipe them.
        _fresh = await container.run_repository.get(run.id)
        _fresh_state = getattr(_fresh, "state", None)
        if not isinstance(_fresh_state, dict):
            _fresh_state = run.state if isinstance(run.state, dict) else {}
        # Pull the checkpointer's reducer-applied values (e.g. _sum_usage) so a
        # failure never regresses to the hand-rolled `current_state` overwrite,
        # which would undercount token-usage fields accumulated across loop
        # re-executions. aget_state must never raise here — a failure handler
        # that raises would swallow the original error.
        try:
            _fail_snap = await runner.graph.aget_state(_config(run.id))
            _checkpoint_state = dict(_fail_snap.values) if _fail_snap and _fail_snap.values else {}
        except Exception:
            _checkpoint_state = {}
        run.state = await merge_out_of_band_state(
            container.run_repository, run.id,
            {**_fresh_state, **current_state, **_checkpoint_state, "error": error_msg},
        )
        run.current_step = None
        _persist_trace(extra_errors=[error_msg])
        run.touch()
        await container.run_repository.update(run)
        await run_on_finish(runner, run, container.run_repository)
        return

    snap = await runner.graph.aget_state(_config(run.id))
    run.status = _langgraph_status(snap, runner)
    run.current_step = snap.next[0] if snap.next else None
    # Re-fetch first: a concurrent progress callback may have written
    # out-of-band Mongo-only keys (_agent_progress_*) to this run since we
    # last read it — a wholesale overwrite here would silently wipe them.
    _fresh = await container.run_repository.get(run.id)
    _fresh_state = getattr(_fresh, "state", None)
    if not isinstance(_fresh_state, dict):
        _fresh_state = run.state if isinstance(run.state, dict) else {}
    run.state = await merge_out_of_band_state(
        container.run_repository, run.id, {**_fresh_state, **dict(snap.values)}
    )
    if run.status == "completed":
        fail_run_ending_on_failed_step(run)

    active_interrupt_type: str | None = None
    for task in snap.tasks:
        for intr in task.interrupts:
            if isinstance(intr.value, dict):
                active_interrupt_type = intr.value.get("type")
                break
        if active_interrupt_type:
            break
    if not active_interrupt_type:
        for intr in getattr(snap, "interrupts", ()):
            if isinstance(intr.value, dict):
                active_interrupt_type = intr.value.get("type")
                break

    if run.status == "waiting_agent" and run.current_step:
        agent_url: str | None = None
        for task in snap.tasks:
            for intr in task.interrupts:
                if isinstance(intr.value, dict) and intr.value.get("type") == "waiting_agent":
                    agent_url = intr.value.get("agent_url")
                    break
            if agent_url:
                break
        if not agent_url:
            for intr in getattr(snap, "interrupts", ()):
                if isinstance(intr.value, dict) and intr.value.get("type") == "waiting_agent":
                    agent_url = intr.value.get("agent_url")
                    break
        if agent_url:
            run.agent_url = agent_url
    _persist_trace()
    run.touch()
    await container.run_repository.update(run)
    await run_on_finish(runner, run, container.run_repository)

    if run.status == "waiting_approval" and base_url and run.current_step:
        step = next((s for s in runner.steps if s["id"] == run.current_step), None)
        from app.infrastructure.orchestration.yaml_graph import notify_dynamic_gate
        if await notify_dynamic_gate(step, run.id, snap, dict(snap.values or {})):
            return
        is_agent_ask_context = (
            step and step.get("type") in ("langgraph-agent", "claude-agent")
            and active_interrupt_type == "ask_context"
        )
        if (step and (step.get("type") == "ask_context" or step.get("slack_notifications"))) or is_agent_ask_context:
            from app.core.config import get_settings
            from app.infrastructure.notifications.webhook_notifier import (
                post_slack_ask_context, post_slack_thread_questions,
            )
            settings = get_settings()
            if settings.slack_bot_token and settings.slack_approvals_channel:
                questions: list[str] = []
                for task in snap.tasks:
                    for intr in task.interrupts:
                        if isinstance(intr.value, dict) and intr.value.get("type") == "ask_context":
                            questions = intr.value.get("questions", [])
                if not questions:
                    for intr in getattr(snap, "interrupts", ()):
                        if isinstance(intr.value, dict) and intr.value.get("type") == "ask_context":
                            questions = intr.value.get("questions", [])
                existing_ts = snap.values.get("_slack_ask_context_ts")
                existing_channel = snap.values.get("_slack_ask_context_channel")
                if questions:
                    if existing_ts and existing_channel:
                        # Loop-back: post new questions as a reply in the existing thread
                        await post_slack_thread_questions(
                            settings.slack_bot_token, existing_channel, existing_ts, questions,
                        )
                    else:
                        notif_resp = await post_slack_ask_context(
                            settings.slack_bot_token, settings.slack_approvals_channel,
                            questions, run.id, snap.values,
                        )
                        if notif_resp and notif_resp.get("ok"):
                            ts = notif_resp.get("ts")
                            channel = notif_resp.get("channel")
                            if ts and channel:
                                await runner.graph.aupdate_state(_config(run.id), {
                                    "_slack_ask_context_ts": ts,
                                    "_slack_ask_context_channel": channel,
                                })
                                run.state = {**run.state, "_slack_ask_context_ts": ts, "_slack_ask_context_channel": channel}
                                run.touch()
                                await container.run_repository.update(run)
        elif step and step.get("notify"):
            from app.infrastructure.notifications.webhook_notifier import send_approval_notification
            notif_resp = await send_approval_notification(step["notify"], run.id, snap.values, base_url)
            if notif_resp and notif_resp.get("ok"):
                ts = notif_resp.get("ts")
                channel = notif_resp.get("channel")
                if ts and channel:
                    await runner.graph.aupdate_state(_config(run.id), {"_slack_thread_ts": ts, "_slack_channel": channel})
                    run.state = {**run.state, "_slack_thread_ts": ts, "_slack_channel": channel}
                    run.touch()
                    await container.run_repository.update(run)


async def _execute_graph(
    runner: YamlGraphRunner,
    run: GraphRun,
    container: ApplicationContainer,
) -> None:
    """Run the graph to its first interrupt (or completion) and persist the result."""
    run.step_statuses = _init_step_statuses(runner)
    await _stream_graph(runner, run, container, {"request": run.user_request}, base_url=container.settings.base_url)
    # Remove from live_runners when run reaches a terminal or waiting state.
    # waiting_approval is kept — resume needs the runner with its MemorySaver state.
    if run.status in ("completed", "failed", "cancelled", "rejected"):
        container.live_runners.pop(run.id, None)


# ─── Workflow definition list + create (no path param — must come before run routes) ─────

@router.get("")
async def list_workflows(
    workflow_id: str | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    """List the workflows the caller can see (summary view from the registry).

    ``workflow_id`` (the workflow being edited) adds the workflows granted to
    it — the ones it may call — each marked ``granted_to_workflow``, if the
    caller can see that workflow.
    """
    entries = container.yaml_graph_registry.list_definitions()
    by_id = {e["id"]: e for e in entries}
    granted: set[str] = set()
    if workflow_id and workflow_id in by_id and can_see(by_id[workflow_id]):
        granted = {
            e["id"] for e in entries
            if not can_see(e) and workflow_grant(e, workflow_id) and not e.get("integration")
        }
    return [
        present_sharing(
            {**entry, **ownership_fields(entry, team_editable=True, grant_edits=True)},
            entry,
            workflow_id,
        )
        for entry in entries
        if can_see(entry) or entry["id"] in granted
    ]


def _refuse_if_disabled(workflow: object) -> None:
    """Turn the shared disabled-workflow guard into an HTTP 409."""
    try:
        ensure_workflow_enabled(workflow)
    except WorkflowDisabledError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc


def _guard_sandbox(request: Request, steps: object) -> None:
    """Reject unsandboxed python steps unless the caller holds ADMIN.

    Permissions are put on request.state by OAuthMiddleware. When authorization is
    not enforced the policy grants everything, so this is a no-op — the gate turns
    on with AUTH_ENFORCE_PERMISSIONS, together with the rest of the model.
    """
    from app.infrastructure.auth.authorization import Permission
    from app.infrastructure.auth.sandbox_guard import (
        SandboxNotPermittedError,
        assert_sandbox_allowed,
    )

    permissions = getattr(request.state, "permissions", None)
    if permissions is None:
        # No middleware ran (OAuth disabled, or a direct test client). Fall back to
        # full permissions so behaviour is unchanged where there is no auth at all.
        permissions = frozenset(Permission)
    try:
        assert_sandbox_allowed(steps, permissions)
    except SandboxNotPermittedError as exc:
        raise HTTPException(status_code=403, detail=str(exc)) from exc


async def _guard_combined(
    container: ApplicationContainer, steps: object, workflow_id: str | None = None,
) -> None:
    """Reject a combined_datasource step whose parts would only fail at run time."""
    from app.application.visibility import sources_for_workflow
    from app.infrastructure.orchestration.combined_datasource import combined_step_errors

    errors = await combined_step_errors(
        steps if isinstance(steps, list) else [],
        # Sources granted to this workflow count, though the caller cannot
        # see them anywhere else.
        data_source_backend=sources_for_workflow(
            getattr(container, "data_source_backend", None), workflow_id
        ),
        script_backend=getattr(container, "script_backend", None),
    )
    if errors:
        raise HTTPException(status_code=422, detail="; ".join(errors))


async def _guard_integration(
    container: ApplicationContainer, steps: object, visibility: str | None, team_id: str | None,
    *, require_active: bool = True,
) -> str | None:
    """Integration-only steps (gbrain_*): the integration must be active for
    the workflow's team and the caller allowed to modify it. Returns the
    integration the workflow belongs to (None without such steps)."""
    from app.application.integration_workflows import (
        IntegrationWorkflowError,
        guard_integration_steps,
        workflow_team,
    )

    try:
        return await guard_integration_steps(
            container, steps if isinstance(steps, list) else [], workflow_team(visibility, team_id),
            require_active=require_active,
        )
    except IntegrationWorkflowError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc


class DuplicateWorkflowRequest(BaseModel):
    # Name of the copy; omitted: "<name> (copy)".
    name: str | None = None


def _guard_dynamic(steps: object) -> None:
    """Reject a dynamic step whose config would only fail at run time."""
    from app.infrastructure.orchestration.dynamic.node import validate_dynamic_steps

    from app.infrastructure.orchestration.pubsub_publish import validate_pubsub_publish_steps

    from app.domain.models.mcp_access import validate_mcp_access_steps

    errors = (
        validate_dynamic_steps(steps) + validate_pubsub_publish_steps(steps)
        + validate_mcp_access_steps(steps)
    )
    if errors:
        raise HTTPException(status_code=422, detail="; ".join(errors))


@router.post("", status_code=201)
async def create_workflow(
    request: Request,
    body: WorkflowDefinitionRequest,
    container: ApplicationContainer = Depends(get_container),
):
    """Create a new workflow definition and store it in the backend."""
    _require_backend(container)
    assert container.workflow_backend is not None
    _guard_sandbox(request, body.steps + body.on_finish)
    _guard_dynamic(body.steps)
    await _guard_combined(container, body.steps, body.id)
    _guard_on_finish(body.id, body.steps, body.on_finish)
    integration = await _guard_integration(container, body.steps + body.on_finish, body.visibility, body.team_id)

    existing = await container.workflow_backend.get(body.id)
    if existing is not None:
        raise HTTPException(status_code=409, detail=f"Workflow '{body.id}' already exists")

    await capture_inline_scripts(body.id, body.steps, container.script_backend)

    defn = WorkflowDefinition(
        id=body.id,
        name=body.name,
        description=body.description,
        steps=normalize_edges(body.steps),
        on_finish=body.on_finish,
        ui=body.ui,
        use_meta_llm=body.use_meta_llm,
        fail_on_quota=body.fail_on_quota,
        use_storage=body.use_storage,
        brain_access=body.brain_access,
        brain_write_prefixes=_validated_brain_write_prefixes(body.brain_write_prefixes),
        enabled=body.enabled,
        integration=integration,
        **visibility_kwargs(body.visibility, body.team_id),
    )
    saved = await container.workflow_backend.create(defn)
    await container.refresh_runner(body.id)
    return present_sharing(saved.model_dump(mode="json"), saved)


# ─── Run endpoints ────────────────────────────────────────────────────────────
# IMPORTANT: these routes MUST be registered before /{workflow_id} routes so
# that Starlette does not match "runs" as a {workflow_id} path parameter.

@router.get("/runs")
async def list_runs(
    limit: int = 50,
    offset: int = 0,
    workflow_id: str | None = None,
    status: str | None = None,
    search: str | None = None,
    exclude_workflow_ids: list[str] | None = Query(default=None),
    container: ApplicationContainer = Depends(get_container),
):
    """List recent workflow runs, newest first.

    Optional filters: workflow_id, status (running|waiting_approval|completed|failed|cancelled),
    search (case-insensitive substring match on user_request),
    exclude_workflow_ids (exclude runs belonging to these workflow IDs).
    Supports offset-based pagination via offset + limit.
    Returns {runs, total}.

    Runs of workflows the caller cannot see are left out (a private workflow's
    runs are its owner's).
    """
    hidden = await hidden_workflow_ids(container.workflow_backend)
    if hidden:
        if workflow_id in hidden:
            return {"runs": [], "total": 0}
        exclude_workflow_ids = list(exclude_workflow_ids or []) + hidden
    runs, total = await asyncio.gather(
        container.run_repository.list_recent(
            limit=limit, offset=offset, workflow_id=workflow_id,
            status=status, search=search, exclude_workflow_ids=exclude_workflow_ids,
            summary=True,
        ),
        container.run_repository.count_recent(
            workflow_id=workflow_id, status=status, search=search,
            exclude_workflow_ids=exclude_workflow_ids,
        ),
    )
    # A paused run is the one row that is also an action: the approval panel
    # reads its interrupt payload, which lives in step_outputs. Those are read
    # back in full — there are only ever a handful of them — while the rest of
    # the page stays projected.
    waiting = [r for r in runs if r.status in ("waiting_approval", "waiting_agent")]
    if waiting:
        full = await asyncio.gather(
            *[container.run_repository.get(r.id) for r in waiting]
        )
        by_id = {r.id: r for r in full if r is not None}
        runs = [by_id.get(r.id, r) for r in runs]
    run_responses = await asyncio.gather(*[
        _run_response(
            run,
            _get_runner_for_run(run, container),
            partial=run.status not in ("waiting_approval", "waiting_agent"),
        )
        for run in runs
    ])
    return {"runs": list(run_responses), "total": total}


@router.get("/runs/groups")
async def list_run_groups(
    limit: int = Query(default=20, ge=1, le=100),
    offset: int = Query(default=0, ge=0),
    search: str | None = None,
    exclude_workflow_ids: list[str] | None = Query(default=None),
    container: ApplicationContainer = Depends(get_container),
):
    """Runs grouped by workflow, the group with the newest run first.

    Each group carries its newest run (as a row of ``GET /workflows/runs``),
    how many runs it has, and how many of them completed, failed or are still
    running (incl. waiting for approval or an agent). Open a group with
    ``GET /workflows/runs?workflow_id=…``. Returns ``{groups, total}``, where
    ``total`` counts groups. Same visibility as the run list.
    """
    hidden = await hidden_workflow_ids(container.workflow_backend)
    if hidden:
        exclude_workflow_ids = list(exclude_workflow_ids or []) + hidden
    groups, total = await container.run_repository.list_groups(
        limit=limit, offset=offset, search=search, exclude_workflow_ids=exclude_workflow_ids,
    )
    latest = {
        r.id: r for r in await container.run_repository.get_summaries([g["latest_id"] for g in groups])
    }
    rows = []
    for g in groups:
        run = latest.get(g["latest_id"])
        if run is None:
            continue  # deleted between the two reads
        row = await _run_response(run, _get_runner_for_run(run, container), partial=True)
        rows.append({
            "workflow_id": g["workflow_id"],
            "workflow_name": row["workflow_name"],
            "workflow_integration": row.get("workflow_integration"),
            "latest": row,
            "counts": {"completed": g["completed"], "failed": g["failed"], "running": g["running"]},
            "total": g["total"],
        })
    return {"groups": rows, "total": total}


@router.post("/runs")
async def start_run(
    body: RunRequest,
    background_tasks: BackgroundTasks,
    container: ApplicationContainer = Depends(get_container),
):
    """Start a new workflow run.

    Fetches the latest workflow definition from the backend (if configured),
    builds a fresh runner, and stores it in live_runners for the duration of
    the run.  The definition is also snapshotted into GraphRun so that
    approval-resume always uses the same version.
    """
    if container.workflow_backend is not None:
        defn = await container.workflow_backend.get(body.workflow_id)
        if defn is None:
            raise HTTPException(
                status_code=404, detail=f"Workflow '{body.workflow_id}' not found"
            )
        _refuse_if_disabled(defn)
        runner = build_runner_from_definition(
            defn,
            llm=container.llm,
            llm_factory=container.llm_factory,
            mcp_tools_provider=container.mcp_tools_provider,
            registry=container.yaml_graph_registry,
            run_repository=container.run_repository,
            openhands=container.openhands,
            checkpointer=container.checkpointer,
        )
        if container.agent_backend is not None:
            runner._agent_backend = container.agent_backend
        runner._callback_base_url = container.settings.base_url
        definition_snapshot: dict | None = defn.to_raw_dict()
    else:
        # Legacy path: no backend configured, use registry directly (tests).
        runner = container.yaml_graph_registry.get(body.workflow_id)
        if runner is None:
            raise HTTPException(
                status_code=404, detail=f"Workflow '{body.workflow_id}' not found"
            )
        _refuse_if_disabled(runner)
        definition_snapshot = None

    thread_id = str(uuid4())
    container.live_runners[thread_id] = runner
    container._inject_runner_dependencies(runner)

    run = GraphRun(
        id=thread_id,
        graph_id=body.workflow_id,
        user_request=body.user_request,
        status="running",
        workflow_definition=definition_snapshot,
    )
    await container.run_repository.create(run)
    background_tasks.add_task(_execute_graph, runner, run, container)

    return await _run_response(run, runner)


@router.get("/runs/{run_id}/trace")
async def get_run_trace(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Return the trace data for a run (LLM calls, tool calls, token usage, latency, errors).

    Supports live polling — partial data is returned while the run is still in progress.
    If LANGCHAIN_TRACING_V2 is enabled and a LangSmith run ID is recorded,
    a link to the LangSmith UI is included in the response.
    """
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await ensure_run_visible(container.workflow_backend, run)

    langsmith_url: str | None = None
    if run.langsmith_run_id:
        project = os.environ.get("LANGCHAIN_PROJECT", "default")
        langsmith_url = (
            f"https://smith.langchain.com/projects/{project}/runs/{run.langsmith_run_id}"
        )

    return {
        "run_id": run_id,
        "status": run.status,
        "trace_data": run.trace_data or {},
        # Progress messages reported by spawned k8s agents (pi-agent) via
        # POST /runs/{run_id}/agent/progress — e.g. each MCP tool call and
        # result. These never go through RunTraceAccumulator (that only sees
        # LLM/tool calls made in-process) so they're surfaced separately here.
        "agent_progress": run.state.get(f"_agent_progress_{run.current_step or '_unscoped'}", []),
        "langsmith_run_id": run.langsmith_run_id,
        "langsmith_url": langsmith_url,
    }


@router.get("/runs/{run_id}")
async def get_run(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await ensure_run_visible(container.workflow_backend, run)
    runner = _get_runner_for_run(run, container)
    return await _run_response(
        run, runner, run_repository=container.run_repository,
        output_store=getattr(container, "step_output_store", None),
        display_budget_bytes=int(getattr(
            container.settings, "step_output_display_max_bytes", 2 * 1024 * 1024,
        )),
    )


@router.post("/runs/{run_id}/approve")
async def approve_run(
    run_id: str,
    request: Request,
    background_tasks: BackgroundTasks,
    body: ApproveRequest | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    try:
        run, runner = await run_control.approve_run(container, run_id)
    except RunControlError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc

    corrections = body.corrections if body else None
    claims = getattr(request.state, "jwt_claims", None) or {}
    approver_id = claims.get("sub")
    approver_name = (
        claims.get("name") or claims.get("preferred_username") or claims.get("email")
    )
    background_tasks.add_task(
        run_control._resume_approved, runner, run, container, corrections,
        approver_name, approver_id,
    )

    return await _run_response(run, runner)


@router.post("/runs/{run_id}/reject")
async def reject_run(
    run_id: str,
    request: Request,
    background_tasks: BackgroundTasks,
    body: RejectRequest | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    try:
        run, runner = await run_control.reject_run(container, run_id)
    except RunControlError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc

    claims = getattr(request.state, "jwt_claims", None) or {}
    approver_id = claims.get("sub")
    approver_name = (
        claims.get("name") or claims.get("preferred_username") or claims.get("email")
    )
    background_tasks.add_task(
        run_control._resume_rejected, runner, run, container,
        body.reason if body else None,
        approver_name, approver_id,
    )

    return await _run_response(run, runner)


@router.delete("/runs/{run_id}", status_code=204)
async def delete_run(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Delete a run and terminate all its connected agents."""
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await ensure_run_visible(container.workflow_backend, run)
    from app.services.agent_cleanup import cleanup_run_agents
    from app.application.runner_workspaces import spawn_remove_run_workspaces, _build_workspace_snapshot
    # Snapshot workspace records BEFORE deleting the run document so the
    # background removal task does not re-read a document that is about to
    # be deleted.  Only remove for terminal-status runs; a live run's directory
    # is still being written to.
    # _build_workspace_snapshot reads BOTH the new runner_workspaces field AND
    # legacy _runner_workspace_* state keys so old runs are covered too.
    _FINAL_STATUSES = ("completed", "failed", "cancelled", "rejected")
    if run.status in _FINAL_STATUSES:
        _ws_snapshot = _build_workspace_snapshot(run)
        spawn_remove_run_workspaces(run_id, container.run_repository, workspace_snapshot=_ws_snapshot)
    # Agent cleanup (k8s/docker, broker grant revocation) — no workspace arg
    # since workspace removal is handled separately above.
    await cleanup_run_agents(run_id, container.settings, run_repository=None)
    # Drop the run's download manifest and unpin the streams it held. Without
    # the unpin those streams would keep their retention exemption for good and
    # the sweep would never reclaim them.
    from app.application.data_artifacts import forget_run_artifacts
    await forget_run_artifacts(
        container.stream_store,
        getattr(container, "data_artifact_backend", None),
        run_id,
    )
    # And the run's stored step outputs (runs/<run_id>/...).
    _outputs = getattr(container, "step_output_store", None)
    if _outputs is not None:
        try:
            await _outputs.delete_run(run_id)
        except Exception:  # noqa: BLE001 — deleting a run must not fail on this
            logger.warning("run %s: could not delete stored step outputs", run_id, exc_info=True)
    container.live_runners.pop(run_id, None)
    await container.run_repository.delete(run_id)


@router.post("/runs/{run_id}/terminate")
async def terminate_run(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Terminate a running agent and mark the run as failed."""
    try:
        run = await run_control.terminate_run(container, run_id)
    except RunControlError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc
    return await _run_response(run)


@router.post("/runs/{run_id}/retry")
async def retry_run(
    run_id: str,
    background_tasks: BackgroundTasks,
    container: ApplicationContainer = Depends(get_container),
):
    """Retry a failed run from the last completed step, skipping already-finished steps."""
    try:
        run, runner, resume_input = await run_control.retry_run(container, run_id)
    except RunControlError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc

    background_tasks.add_task(run_control._retry_graph, runner, run, container, resume_input)

    return await _run_response(run, runner)


@router.post("/runs/{run_id}/restart-from-step")
async def restart_from_step(
    run_id: str,
    body: RestartFromStepRequest,
    background_tasks: BackgroundTasks,
    container: ApplicationContainer = Depends(get_container),
):
    try:
        run, runner, resume_input = await run_control.restart_from_step(
            container, run_id, body.step_id
        )
    except RunControlError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc

    background_tasks.add_task(run_control._retry_graph, runner, run, container, resume_input)
    return await _run_response(run, runner)


# ─── Workflow definition detail / update / delete ─────────────────────────────
# These routes use {workflow_id} path parameters and MUST be registered AFTER
# the /runs/... routes above so Starlette does not match "runs" as a {workflow_id}.

@router.get("/{workflow_id}")
async def get_workflow(
    workflow_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Get the full definition of a workflow."""
    _require_backend(container)
    assert container.workflow_backend is not None

    defn = await container.workflow_backend.get(workflow_id)
    if defn is None:
        raise HTTPException(status_code=404, detail=f"Workflow '{workflow_id}' not found")
    return present_sharing(defn.model_dump(mode="json"), defn)


@router.get("/{workflow_id}/graph")
async def get_workflow_graph(
    workflow_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """The workflow as a graph: nodes, edges, and which edges nobody declared.

    One authority on what a definition means. Reading the edges off a step list
    means applying the fall-through rule, and every place that did so was a
    place it could be applied differently — which is how the canvas came to draw
    a graph the engine did not run. Definitions saved since normalisation state
    every edge outright, so for those this is simply what is stored; for one
    written earlier, `implicit_edges` names what step order is contributing.
    """
    _require_backend(container)
    assert container.workflow_backend is not None

    defn = await container.workflow_backend.get(workflow_id)
    if defn is None:
        raise HTTPException(status_code=404, detail=f"Workflow '{workflow_id}' not found")

    stored = defn.steps or []
    normalized = normalize_edges(stored)
    return {
        "id": workflow_id,
        "nodes": [
            {"id": s.get("id"), "type": s.get("type"), "name": s.get("name") or s.get("id")}
            for s in normalized
            if isinstance(s, dict) and s.get("id")
        ],
        "edges": [
            {"source": src, "target": dst}
            for src, dst in sorted(declared_edges(normalized))
        ],
        "implicit_edges": [
            {"source": src, "target": dst}
            for src, dst in implicit_edges(stored)
        ],
    }


async def _repo_guard(coro) -> None:
    """Edits of items from a definition repository (app.application.definition_repos.items)."""
    from app.application.definition_repos.items import RepoError

    try:
        await coro
    except RepoError as exc:
        raise HTTPException(status_code=exc.status_code, detail=str(exc)) from None


@router.put("/{workflow_id}")
async def update_workflow(
    workflow_id: str,
    request: Request,
    body: WorkflowDefinitionUpdateRequest,
    container: ApplicationContainer = Depends(get_container),
):
    """Update an existing workflow definition.

    In-flight runs are not affected — they continue with the definition
    snapshot captured at run-start time.  New runs will use this version.
    """
    _require_backend(container)
    assert container.workflow_backend is not None
    if body.steps is not None:
        _guard_sandbox(request, body.steps + (body.on_finish or []))
        _guard_dynamic(body.steps)
        await _guard_combined(container, body.steps, workflow_id)

    existing = await container.workflow_backend.get(workflow_id)
    if existing is None:
        raise HTTPException(status_code=404, detail=f"Workflow '{workflow_id}' not found")
    if existing.readonly:
        raise HTTPException(status_code=403, detail=f"Workflow '{workflow_id}' is read-only")
    integration = await _guard_integration(
        container, body.steps,
        body.visibility or existing.visibility,
        body.team_id or (existing.team_id if (body.visibility or existing.visibility) == "team" else None),
        require_active=normalize_edges(body.steps) != normalize_edges(existing.steps or []),
    )

    on_finish = list(existing.on_finish or []) if body.on_finish is None else body.on_finish
    _guard_on_finish(workflow_id, body.steps, on_finish)
    await capture_inline_scripts(workflow_id, body.steps, container.script_backend)

    defn = WorkflowDefinition(
        id=workflow_id,
        name=body.name,
        description=body.description,
        steps=normalize_edges(body.steps),
        on_finish=on_finish,
        ui=body.ui,
        use_meta_llm=(
            existing.use_meta_llm if body.use_meta_llm is None else body.use_meta_llm
        ),
        fail_on_quota=(
            existing.fail_on_quota if body.fail_on_quota is None else body.fail_on_quota
        ),
        use_storage=(
            existing.use_storage if body.use_storage is None else body.use_storage
        ),
        brain_access=(
            existing.brain_access if body.brain_access is None else body.brain_access
        ),
        brain_write_prefixes=(
            existing.brain_write_prefixes
            if body.brain_write_prefixes is None
            else _validated_brain_write_prefixes(body.brain_write_prefixes)
        ),
        enabled=existing.enabled if body.enabled is None else body.enabled,
        created_at=existing.created_at,
        # An integration workflow stays one (and stays admin-only) even when
        # its integration steps are edited out; the pack markers are the
        # server's, never the client's.
        integration=existing.integration or integration,
        managed_by=existing.managed_by,
        default_key=existing.default_key,
        pack_version=existing.pack_version,
        **visibility_kwargs(body.visibility, body.team_id),
    )
    from app.application.definition_repos import items as repo_items
    await _repo_guard(repo_items.before_save(container, "workflow", existing, defn, body.visibility))
    saved = await container.workflow_backend.update(workflow_id, defn)
    await container.refresh_runner(workflow_id)
    return present_sharing(saved.model_dump(mode="json"), saved)


@router.post("/{workflow_id}/duplicate", status_code=201)
async def duplicate_workflow(
    workflow_id: str,
    body: DuplicateWorkflowRequest | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    """Copy a workflow: new id, ``enabled: false``, same steps and scope.

    The copy keeps ``integration`` (an integration workflow's copy stays
    admin-only) but drops ``managed_by`` / ``default_key``, so "recreate
    default workflows" never overwrites it.
    """
    from app.application.integration_workflows import IntegrationWorkflowError, duplicate_workflow as _duplicate

    _require_backend(container)
    try:
        saved = await _duplicate(container, workflow_id, (body or DuplicateWorkflowRequest()).name)
    except IntegrationWorkflowError as exc:
        raise HTTPException(status_code=exc.status_code, detail=exc.detail) from exc
    return present_sharing(saved.model_dump(mode="json"), saved)


@router.delete("/{workflow_id}", status_code=204)
async def delete_workflow(
    workflow_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Delete a workflow definition."""
    _require_backend(container)
    assert container.workflow_backend is not None

    existing = await container.workflow_backend.get(workflow_id)
    if existing is None:
        raise HTTPException(status_code=404, detail=f"Workflow '{workflow_id}' not found")
    if existing.readonly:
        raise HTTPException(status_code=403, detail=f"Workflow '{workflow_id}' is read-only")
    from app.application.definition_repos import items as repo_items
    await _repo_guard(repo_items.before_delete(container, "workflow", existing))

    await container.workflow_backend.delete(workflow_id)
    await container.refresh_runner(workflow_id)


# ─── Grants (after the item routes) ───────────────────────────────────────────

add_grant_routes(router, "workflow")
