"""Agent callback routes — used by running agent servers to communicate with the backend.

Protocol
--------
The agent server calls these endpoints over HTTP to:
  - Report its output when done  (POST /runs/{run_id}/agent/output)
  - Ask a clarifying question    (POST /runs/{run_id}/agent/question)
  - Long-poll for an answer      (GET  /runs/{run_id}/agent/input)
  - Receive the answer           (POST /runs/{run_id}/agent/reply)
  - Send a progress message      (POST /runs/{run_id}/agent/progress)

Route ordering note
-------------------
This router uses a ``/runs`` prefix (no ``/workflows`` prefix) so it does not
conflict with the existing workflows router.  Routes with literal segments
(``/agent/output``, ``/agent/input``, etc.) are all registered before any
parameterised ``/{run_id}`` catch-all routes in other routers.
"""
from __future__ import annotations

import asyncio
import logging
from typing import Any

from fastapi import APIRouter, BackgroundTasks, Depends, HTTPException, Request
from fastapi.responses import JSONResponse
from langgraph.types import Command
from pydantic import BaseModel

from app.api.dependencies import get_container
from app.core.container import ApplicationContainer
from app.infrastructure.orchestration.yaml_graph import stream_graph_to_pause
from app.services import agent_inbox

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/runs", tags=["agent-callbacks"])

# ---------------------------------------------------------------------------
# In-memory state for question/answer long-poll
# ---------------------------------------------------------------------------
# These are intentionally module-level (not per-request) so all coroutines
# sharing the same process can communicate via them.  They are keyed by run_id.

_answer_events = agent_inbox.answer_events
_answers = agent_inbox.answers
_questions = agent_inbox.questions

_LONG_POLL_TIMEOUT = 600.0  # 10 minutes


# ---------------------------------------------------------------------------
# Caller authentication
# ---------------------------------------------------------------------------
# These routes are outside user authentication (app.api.middleware.auth): the
# agent server holds no user credential. Carrier hands each agent step a signed
# callback grant (app.infrastructure.auth.callback_grant) that it presents as a
# bearer token. While AGENT_CALLBACK_GRANT_REQUIRED (or AGENT_IDENTITY_REQUIRED)
# is off, an older agent that sends no grant is still accepted, unless a grant
# was already presented for the same run step: a step that has proved itself
# once cannot be impersonated by a caller that merely knows the run id.

_SEEN_PREFIX = "cbseen:"


def _seen_key(run_id: str, step_id: str | None) -> str:
    return f"{_SEEN_PREFIX}{run_id}:{step_id or '_unscoped'}"


def _callback_audit(run_id: str, kind: str, *, auth: str, outcome: str, step_id: str | None = None,
                    identity: str = "", bound_to: str | None = None) -> None:
    """One line per agent callback: how the caller authenticated and what happened."""
    import json as _json

    record = {
        "run_id": run_id, "kind": kind, "step_id": step_id or None, "auth": auth,
        "identity": identity or None, "bound_to": bound_to, "outcome": outcome,
    }
    logger.info("callback_audit %s", _json.dumps(record, sort_keys=True))


async def authorize_callback(request: Request, run: Any, kind: str, settings: Any | None = None) -> None:
    """Check the caller of an agent callback on *run*; raise 401/403 if it may not.

    A presented grant must be valid for this run and this kind of callback, and
    its sender binding must hold. A request without one passes only in rollout
    mode, and only if no grant has been seen for the run's current step.
    """
    from app.core.config import get_settings
    from app.infrastructure.auth.agent_grant import get_revocations
    from app.infrastructure.auth.agent_identity import IdentityError, check_sender, request_url
    from app.infrastructure.auth.callback_grant import looks_like_callback_grant, verify_callback_grant

    settings = settings or get_settings()
    run_id = run.id
    raw = request.headers.get("authorization", "")
    token = raw[7:].strip() if raw[:7].lower() == "bearer " else ""

    if token and looks_like_callback_grant(token):
        grant = verify_callback_grant(token, settings.resolved_callback_grant_signing_key())
        if grant is None or grant.run_id != run_id or kind not in grant.kinds:
            reason = "invalid grant" if grant is None else (
                "grant is for another run" if grant.run_id != run_id else f"grant does not allow '{kind}'")
            _callback_audit(run_id, kind, auth="grant", outcome=f"rejected: {reason}",
                            step_id=grant.step_id if grant else None)
            raise HTTPException(status_code=401, detail="Invalid agent callback grant")
        bound_to = (grant.cnf or {}).get("kind") or None
        try:
            identity = await check_sender(
                grant, token, {k.lower(): v for k, v in request.headers.items()},
                method=request.method, url=request_url(request.scope), settings=settings,
            )
        except IdentityError as exc:
            _callback_audit(run_id, kind, auth="grant", outcome=f"identity: {exc}",
                            step_id=grant.step_id, bound_to=bound_to)
            raise HTTPException(status_code=403, detail="Agent identity not verified") from exc
        if run.current_step and grant.step_id and grant.step_id != run.current_step:
            # Parallel branches can run several agent steps at once, and
            # current_step names only one of them, so this is noted, not refused.
            logger.info("run %s: callback grant of step '%s' while current step is '%s'",
                        run_id, grant.step_id, run.current_step)
        await get_revocations().revoke(_seen_key(run_id, grant.step_id), float(grant.expires_at))
        _callback_audit(run_id, kind, auth="grant", outcome="ok", step_id=grant.step_id,
                        identity=identity, bound_to=bound_to)
        return

    required = bool(getattr(settings, "agent_callback_grant_required", False)
                    or getattr(settings, "agent_identity_required", False))
    if required:
        _callback_audit(run_id, kind, auth="none", outcome="rejected: grant required", step_id=run.current_step)
        raise HTTPException(status_code=401, detail="Agent callback grant required")
    if await get_revocations().is_revoked(_seen_key(run_id, run.current_step)):
        _callback_audit(run_id, kind, auth="none", outcome="rejected: step already used a grant",
                        step_id=run.current_step)
        raise HTTPException(status_code=401, detail="Agent callback grant required")
    _callback_audit(run_id, kind, auth="run_id-only", outcome="ok", step_id=run.current_step)


def _get_or_create_event(run_id: str) -> asyncio.Event:
    return agent_inbox.event_for(run_id)


# ---------------------------------------------------------------------------
# Request/response models
# ---------------------------------------------------------------------------

class AgentOutputBody(BaseModel):
    output: dict[str, Any]


class AgentQuestionBody(BaseModel):
    question: str
    options: list[str] | None = None


class AgentReplyBody(BaseModel):
    answer: str


class AgentProgressBody(BaseModel):
    message: str


# ---------------------------------------------------------------------------
# Routes
# ---------------------------------------------------------------------------

@router.post("/{run_id}/agent/output", status_code=202)
async def agent_output(
    run_id: str,
    body: AgentOutputBody,
    background_tasks: BackgroundTasks,
    request: Request,
    container: ApplicationContainer = Depends(get_container),
):
    # DEPRECATED: primary output delivery now via GET /poll on the agent.
    # Kept for backward compatibility.
    """Called by the agent when it has finished and has an output to report.

    Resumes the paused LangGraph run with the agent's output.
    """
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await authorize_callback(request, run, "output")
    if run.status not in ("waiting_agent", "running"):
        raise HTTPException(
            status_code=409,
            detail=f"Run is not in a state to receive agent output (status={run.status})",
        )

    # The live runner, else one from the run's definition snapshot, else the
    # registry's — covers runs paused by another replica or before a restart.
    runner = container.runner_for_run(run)
    if runner is None:
        raise HTTPException(
            status_code=404,
            detail=f"Runner for run '{run_id}' not found (workflow '{run.graph_id}' not in registry)",
        )

    # If the agent reported a failure, propagate it as a run failure instead of
    # resuming the graph with an error string as output.
    if "error" in body.output:
        error_msg = str(body.output["error"])
        logger.warning("run %s: agent reported error: %s", run_id, error_msg[:200])
        run.status = "failed"
        run.state = {**(run.state or {}), "error": f"Agent error: {error_msg}"}
        run.agent_url = None
        if run.current_step:
            run.step_statuses = {**(run.step_statuses or {}), run.current_step: "failed"}
            run.step_outputs = {**(run.step_outputs or {}), run.current_step: {"error": error_msg}}
        run.touch()
        await container.run_repository.update(run)
        # Terminate agent container (best-effort — pod sent the callback so it's still alive)
        try:
            from app.runtime.k8s import K8sRuntime
            await K8sRuntime(namespace=container.settings.agent_namespace).terminate_by_run_id(None, run_id)
        except Exception:
            logger.debug("run %s: k8s cleanup on agent error failed", run_id, exc_info=True)
        try:
            from app.runtime.docker import DockerRuntime
            await DockerRuntime(
                registry_username=container.settings.docker_registry_username,
                registry_password=container.settings.docker_registry_password,
            ).terminate_by_run_id(None, run_id)
        except Exception:
            logger.debug("run %s: docker cleanup on agent error failed", run_id, exc_info=True)
        return {"run_id": run_id, "status": "failed"}

    # Transition status immediately so the polling client sees the change
    # even before the background task drains.
    run.status = "running"
    run.agent_url = None
    run.touch()
    await container.run_repository.update(run)

    background_tasks.add_task(
        _resume_with_output,
        runner, run, container, body.output,
    )

    return {"run_id": run_id, "status": "resuming"}


async def _resume_with_output(runner, run, container: ApplicationContainer, output: dict) -> None:
    try:
        await stream_graph_to_pause(
            runner, run, container.run_repository,
            Command(resume={"output": output}),
            base_url=container.settings.base_url,
        )
    except Exception:
        logger.exception("run %s: failed to resume after agent output", run.id)
    finally:
        if run.status in ("completed", "failed", "cancelled", "rejected"):
            container.live_runners.pop(run.id, None)


@router.post("/{run_id}/agent/question", status_code=202)
async def agent_question(
    run_id: str,
    body: AgentQuestionBody,
    request: Request,
    container: ApplicationContainer = Depends(get_container),
):
    """Called by the agent when it needs to ask a clarifying question.

    Stores the question so the frontend can display it and wait for a reply.
    The agent should then call GET /runs/{run_id}/agent/input to long-poll for
    the answer.
    """
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await authorize_callback(request, run, "question")

    _questions[run_id] = {
        "question": body.question,
        "options": body.options,
    }
    # Reset the answer event so the agent's next poll will block until a reply
    # arrives.
    event = _get_or_create_event(run_id)
    event.clear()
    _answers.pop(run_id, None)

    run.state = {**(run.state or {}), "_pending_question": {"question": body.question, "options": body.options}}
    run.touch()
    await container.run_repository.update(run)

    # A dynamic-workflow job: its meta-agent answers (or asks a human itself).
    if run.kind == "job" and run.parent_run_id:
        from app.infrastructure.orchestration.dynamic.hub import route_live_question

        if route_live_question(run.parent_run_id, run.id, body.question):
            logger.info("run %s: job agent's question routed to the meta-agent", run_id)
            return {"run_id": run_id, "status": "question_stored"}

    # Send Slack notification so the user can answer from Slack (thread reply)
    # or from the UI popup. Only fires once per question (first ask).
    try:
        from app.core.config import get_settings
        from app.infrastructure.notifications.webhook_notifier import post_slack_ask_context
        settings = get_settings()
        if settings.slack_bot_token and settings.slack_approvals_channel:
            existing_ts = (run.state or {}).get("_slack_ask_context_ts")
            if not existing_ts:
                notif_resp = await post_slack_ask_context(
                    settings.slack_bot_token,
                    settings.slack_approvals_channel,
                    [body.question],
                    run_id,
                    run.state or {},
                )
                if notif_resp and notif_resp.get("ok"):
                    ts = notif_resp.get("ts")
                    channel = notif_resp.get("channel")
                    if ts and channel:
                        run.state = {**run.state, "_slack_ask_context_ts": ts, "_slack_ask_context_channel": channel}
                        run.touch()
                        await container.run_repository.update(run)
    except Exception:
        logger.exception("run %s: failed to send Slack notification for agent question", run_id)

    logger.info("run %s: agent asked question: %r", run_id, body.question)
    return {"run_id": run_id, "status": "question_stored"}


@router.get("/{run_id}/agent/input")
async def agent_input(
    run_id: str,
    request: Request,
    container: ApplicationContainer = Depends(get_container),
):
    """Long-poll endpoint for the agent to receive an answer.

    The agent calls this endpoint and blocks until a human (or the frontend) has
    submitted an answer via ``POST /runs/{run_id}/agent/reply``.

    Returns 408 if no answer arrives within 10 minutes.
    """
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await authorize_callback(request, run, "input")

    pending = (run.state or {}).get("_pending_answer")
    if pending is not None:
        new_state = {k: v for k, v in (run.state or {}).items() if k != "_pending_answer"}
        run.state = new_state
        run.touch()
        await container.run_repository.update(run)
        _answers.pop(run_id, None)
        _answer_events.pop(run_id, None)
        logger.info("run %s: delivering persisted answer to agent", run_id)
        return {"answer": pending}

    event = _get_or_create_event(run_id)
    try:
        await asyncio.wait_for(event.wait(), timeout=_LONG_POLL_TIMEOUT)
    except asyncio.TimeoutError:
        raise HTTPException(
            status_code=408,
            detail="No answer received within the timeout period",
        )

    answer = _answers.pop(run_id, "")
    _answer_events.pop(run_id, None)
    logger.info("run %s: delivering answer to agent", run_id)
    return {"answer": answer}


@router.post("/{run_id}/agent/reply", status_code=202)
async def agent_reply(
    run_id: str,
    body: AgentReplyBody,
    container: ApplicationContainer = Depends(get_container),
):
    """Called by the frontend (or a test client) to provide an answer to the agent.

    Stores the answer and wakes the long-polling ``GET /agent/input`` request.
    """
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")

    await agent_inbox.deliver_answer(container.run_repository, run_id, body.answer)
    return {"run_id": run_id, "status": "answer_delivered"}


@router.post("/{run_id}/agent/progress", status_code=202)
async def agent_progress(
    run_id: str,
    body: AgentProgressBody,
    request: Request,
    container: ApplicationContainer = Depends(get_container),
):
    """Called by the agent to report incremental progress.

    Stores the progress message in the run state and, if SSE is available,
    emits it to the frontend.
    """
    run = await container.run_repository.get(run_id)
    if run is None:
        raise HTTPException(status_code=404, detail="Run not found")
    await authorize_callback(request, run, "progress")

    import json as _json

    # Scope live progress/token fields to the step that's actually running —
    # a single workflow run can have several langgraph-agent steps in sequence
    # (researcher, planner, coder, ...) and they all report to this same
    # run_id. Without scoping, opening a finished step's detail view would
    # show whichever step is currently streaming instead of that step's own
    # (now-static) history.
    _step_key = run.current_step or "_unscoped"

    # For all state writes below: use a targeted ``set_state_keys`` call when
    # the repository supports it.  This avoids overwriting ``_runner_workspace_*``
    # keys that acp_executor writes concurrently via atomic partial updates.
    _set_keys = getattr(container.run_repository, "set_state_keys", None)

    # Structured token-update message — store in _live_token_usage, skip progress list
    if body.message.startswith("__token__:"):
        try:
            usage = _json.loads(body.message[len("__token__:"):])
            _key = f"_live_token_usage_{_step_key}"
            if callable(_set_keys):
                await _set_keys(run_id, {_key: usage})
            else:
                run.state = {**(run.state or {}), _key: usage}
                run.touch()
                await container.run_repository.update(run)
        except Exception:
            pass  # malformed — fall through to append
        else:
            return {"run_id": run_id, "status": "token_updated"}

    if body.message.startswith("__mcp_start__:"):
        try:
            d = _json.loads(body.message[len("__mcp_start__:"):])
            servers: list = list(run.state.get("_active_mcp_servers", []))
            if d.get("server"):
                servers.append(d["server"])
            if callable(_set_keys):
                await _set_keys(run_id, {"_active_mcp_servers": servers})
            else:
                run.state = {**(run.state or {}), "_active_mcp_servers": servers}
                run.touch()
                await container.run_repository.update(run)
        except Exception:
            pass
        else:
            return {"run_id": run_id, "status": "mcp_started"}

    if body.message.startswith("__mcp_end__:"):
        try:
            d = _json.loads(body.message[len("__mcp_end__:"):])
            servers = list(run.state.get("_active_mcp_servers", []))
            srv = d.get("server")
            if srv in servers:
                servers.remove(srv)
            if callable(_set_keys):
                await _set_keys(run_id, {"_active_mcp_servers": servers})
            else:
                run.state = {**(run.state or {}), "_active_mcp_servers": servers}
                run.touch()
                await container.run_repository.update(run)
        except Exception:
            pass
        else:
            return {"run_id": run_id, "status": "mcp_ended"}

    if body.message.startswith("__tool_start__:"):
        try:
            d = _json.loads(body.message[len("__tool_start__:"):])
            tools: list = list(run.state.get("_active_tools", []))
            if d.get("tool"):
                tools.append(d["tool"])
            if callable(_set_keys):
                await _set_keys(run_id, {"_active_tools": tools})
            else:
                run.state = {**(run.state or {}), "_active_tools": tools}
                run.touch()
                await container.run_repository.update(run)
        except Exception:
            pass
        else:
            return {"run_id": run_id, "status": "tool_started"}

    if body.message.startswith("__tool_end__:"):
        try:
            d = _json.loads(body.message[len("__tool_end__:"):])
            tools = list(run.state.get("_active_tools", []))
            tl = d.get("tool")
            if tl in tools:
                tools.remove(tl)
            if callable(_set_keys):
                await _set_keys(run_id, {"_active_tools": tools})
            else:
                run.state = {**(run.state or {}), "_active_tools": tools}
                run.touch()
                await container.run_repository.update(run)
        except Exception:
            pass
        else:
            return {"run_id": run_id, "status": "tool_ended"}

    if body.message.startswith("__mcp_clear__:"):
        try:
            if callable(_set_keys):
                await _set_keys(run_id, {"_active_mcp_servers": [], "_active_tools": []})
            else:
                run.state = {
                    **(run.state or {}),
                    "_active_mcp_servers": [],
                    "_active_tools": [],
                }
                run.touch()
                await container.run_repository.update(run)
        except Exception:
            pass
        else:
            return {"run_id": run_id, "status": "mcp_cleared"}

    # Unknown sentinel messages (prefixed with "__") are never appended to the
    # progress list — they are control signals, not user-visible progress.
    if body.message.startswith("__"):
        return {"run_id": run_id, "status": "sentinel_ignored"}

    # Append progress message to run state for frontend polling.
    # Use atomic partial write (set_state_keys) when available so concurrent
    # _runner_workspace_* updates from acp_executor are not clobbered.
    _progress_field = f"_agent_progress_{_step_key}"
    progress_list: list = list((run.state or {}).get(_progress_field, []))
    progress_list.append(body.message)
    if callable(_set_keys):
        await _set_keys(run_id, {_progress_field: progress_list})
    else:
        run.state = {**(run.state or {}), _progress_field: progress_list}
        run.touch()
        await container.run_repository.update(run)

    logger.info("run %s: agent progress: %r", run_id, body.message)
    return {"run_id": run_id, "status": "progress_stored"}
