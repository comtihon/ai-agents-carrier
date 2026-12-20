from __future__ import annotations

import hashlib
import hmac
import json
import logging
import re
import time
from datetime import datetime, timezone
from typing import Any

from fastapi import APIRouter, BackgroundTasks, Depends, HTTPException, Request
from fastapi.responses import HTMLResponse, JSONResponse
from langgraph.types import Command
from pydantic import BaseModel

from app.api.dependencies import get_container
from app.core.config import get_settings
from app.core.container import ApplicationContainer
from app.infrastructure.notifications.webhook_notifier import (
    APPROVAL_APPROVE_ACTION,
    APPROVAL_REJECT_ACTION,
    APPROVAL_VETO_ACTION,
    post_slack_thread_reply,
)
from app.infrastructure.orchestration.yaml_graph import stream_graph_to_pause

logger = logging.getLogger(__name__)


def _verify_slack_signature(signing_secret: str, timestamp: str, body: bytes, signature: str) -> bool:
    try:
        if abs(time.time() - float(timestamp)) > 300:
            return False
        sig_base = f"v0:{timestamp}:{body.decode('utf-8')}"
        mac = hmac.new(signing_secret.encode("utf-8"), sig_base.encode("utf-8"), hashlib.sha256)
        return hmac.compare_digest("v0=" + mac.hexdigest(), signature)
    except Exception:
        return False

router = APIRouter(prefix="/callbacks", tags=["callbacks"])


class RejectCallbackBody(BaseModel):
    reason: str | None = None


def _html(title: str, emoji: str, body: str) -> HTMLResponse:
    content = f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <title>{title}</title>
  <style>
    body {{
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      display: flex; align-items: center; justify-content: center;
      min-height: 100vh; margin: 0; background: #0f172a; color: #e2e8f0;
    }}
    .card {{
      text-align: center; padding: 2.5rem 3rem;
      background: #1e293b; border-radius: 1rem;
      border: 1px solid #334155; max-width: 400px;
    }}
    .emoji {{ font-size: 3rem; margin-bottom: 0.75rem; }}
    h1 {{ margin: 0 0 0.5rem; font-size: 1.4rem; color: #f1f5f9; }}
    p  {{ margin: 0; color: #94a3b8; font-size: 0.9rem; }}
  </style>
</head>
<body>
  <div class="card">
    <div class="emoji">{emoji}</div>
    <h1>{title}</h1>
    <p>{body}</p>
  </div>
</body>
</html>"""
    return HTMLResponse(content=content)


async def _do_approve(
    run_id: str,
    container: ApplicationContainer,
    approver_slack_id: str = "",
    approver_name: str = "",
    approver_id: str = "",
    approver_source: str = "",
) -> str:
    run = await container.run_repository.claim_for_resume(run_id)
    if run is None:
        existing = await container.run_repository.get(run_id)
        if existing is None:
            raise HTTPException(status_code=404, detail="Run not found")
        raise HTTPException(status_code=409, detail=f"Run is not awaiting approval (status: {existing.status})")

    runner = container.runner_for_run(run)
    if runner is None:
        raise HTTPException(status_code=404, detail=f"Runner for workflow '{run.graph_id}' not found")

    if approver_slack_id:
        config = {"configurable": {"thread_id": run_id}}
        await runner.graph.aupdate_state(config, {"_slack_approver_id": approver_slack_id})
        run.state = {**run.state, "_slack_approver_id": approver_slack_id}

    # Flip the approval step to finished synchronously so polling clients see
    # the transition immediately. The chunk handler in stream_graph_to_pause
    # may not yield a chunk for the resumed node in all LangGraph versions.
    if run.current_step:
        run.step_statuses[run.current_step] = "finished"
        run.touch()
        await container.run_repository.update(run)
    await stream_graph_to_pause(
        runner, run, container.run_repository,
        Command(resume={
            "approved": True,
            "approver_name": approver_name or None,
            "approver_id": approver_id or None,
            "approver_source": approver_source or None,
            "decided_at": datetime.now(timezone.utc).isoformat(),
        }),
    )
    if run.status in ("completed", "failed", "cancelled", "rejected"):
        container.live_runners.pop(run_id, None)
    logger.info("run %s: approved via callback (approver=%s)", run_id, approver_slack_id or "unknown")
    return run.status


async def _do_reject(
    run_id: str,
    reason: str | None,
    container: ApplicationContainer,
    approver_name: str = "",
    approver_id: str = "",
    approver_source: str = "",
) -> str:
    run = await container.run_repository.claim_for_resume(run_id)
    if run is None:
        existing = await container.run_repository.get(run_id)
        if existing is None:
            raise HTTPException(status_code=404, detail="Run not found")
        raise HTTPException(status_code=409, detail=f"Run is not awaiting approval (status: {existing.status})")

    runner = container.runner_for_run(run)
    if runner is None:
        raise HTTPException(status_code=404, detail=f"Runner for workflow '{run.graph_id}' not found")

    if run.current_step:
        run.step_statuses[run.current_step] = "finished"
        run.touch()
        await container.run_repository.update(run)
    from app.infrastructure.orchestration import on_finish
    # on_finish runs below, once the final status (rejected) is known.
    with on_finish.deferred():
        await stream_graph_to_pause(
            runner, run, container.run_repository,
            Command(resume={
                "approved": False,
                "reason": reason,
                "approver_name": approver_name or None,
                "approver_id": approver_id or None,
                "approver_source": approver_source or None,
                "decided_at": datetime.now(timezone.utc).isoformat(),
            }),
        )
    if run.status == "completed":
        run.status = "rejected"
        run.touch()
        await container.run_repository.update(run)
    await on_finish.run_on_finish(runner, run, container.run_repository)
    if run.status in ("completed", "failed", "cancelled", "rejected"):
        container.live_runners.pop(run_id, None)
    logger.info("run %s: rejected via callback (reason=%s)", run_id, reason)
    return run.status


# ── Data-source approval cases ────────────────────────────────────────────────

async def _decide_approval_case(
    case_id: str,
    approved: bool,
    container: ApplicationContainer,
    user_name: str = "",
    user_id: str = "",
    reason: str = "",
) -> None:
    """Answer one approval case from Slack, and unblock whatever is waiting.

    Two shapes of waiting, one entry point. A case a workflow step opened has a
    run parked at ``waiting_approval`` with the node suspended inside
    ``interrupt()``: resuming the run is what records the decision, because the
    node itself calls ``ApprovalService.decide`` with the approver carried in
    the resume payload. A case an agent's MCP tool call opened has no run to
    resume — the tool is blocked on a poll — so the decision is written here and
    the poll picks it up.
    """
    service = getattr(container, "approval_service", None)
    backend = getattr(container, "approval_backend", None)
    if service is None or backend is None:
        logger.warning("slack: approval case %s arrived with no approvals backend", case_id)
        return
    case = await backend.get(case_id)
    if case is None:
        logger.warning("slack: approval case %s not found", case_id)
        return
    if case.decided:
        logger.info("slack: approval case %s already %s", case_id, case.status)
        return

    if case.surface == "workflow" and case.run_id:
        if approved:
            await _do_approve(
                case.run_id, container,
                approver_slack_id=user_id, approver_name=user_name,
                approver_id=user_id, approver_source="slack",
            )
        else:
            await _do_reject(
                case.run_id, reason or None, container,
                approver_name=user_name, approver_id=user_id,
                approver_source="slack",
            )
        return

    await service.decide(
        case_id,
        approved=approved,
        source="slack",
        decided_by_name=user_name,
        decided_by_id=user_id,
        reason=reason,
    )


# ── POST endpoints (called by machines / API clients) ─────────────────────────

@router.post("/{run_id}/approve")
async def callback_approve(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Approve a paused run. The run_id in the path acts as the auth token."""
    status = await _do_approve(run_id, container, approver_source="slack")
    return {"run_id": run_id, "status": status}


@router.post("/{run_id}/reject")
async def callback_reject(
    run_id: str,
    body: RejectCallbackBody | None = None,
    container: ApplicationContainer = Depends(get_container),
):
    """Reject a paused run. The run_id in the path acts as the auth token."""
    reason = body.reason if body else None
    status = await _do_reject(run_id, reason, container, approver_source="slack")
    return {"run_id": run_id, "status": status}


# ── GET endpoints (opened in browser via Slack link buttons) ──────────────────

@router.get("/{run_id}/approve", response_class=HTMLResponse)
async def callback_approve_get(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Approve via browser link (e.g. Slack button URL). Returns a confirmation page."""
    try:
        await _do_approve(run_id, container, approver_source="slack")
    except HTTPException as exc:
        if exc.status_code == 409:
            return _html(
                "Already actioned", "ℹ️",
                "This run has already been approved or rejected.",
            )
        raise
    return _html("Approved", "✅", "The workflow run has been approved and will continue.")


@router.get("/{run_id}/reject", response_class=HTMLResponse)
async def callback_reject_get(
    run_id: str,
    container: ApplicationContainer = Depends(get_container),
):
    """Reject via browser link (e.g. Slack button URL). Returns a confirmation page."""
    try:
        await _do_reject(run_id, reason=None, container=container, approver_source="slack")
    except HTTPException as exc:
        if exc.status_code == 409:
            return _html(
                "Already actioned", "ℹ️",
                "This run has already been approved or rejected.",
            )
        raise
    return _html("Rejected", "🚫", "The workflow run has been rejected and will not continue.")


# ── Slack interactive endpoint (button clicks update the message in-channel) ──

@router.post("/slack/interactive")
async def slack_interactive(
    request: Request,
    background_tasks: BackgroundTasks,
    container: ApplicationContainer = Depends(get_container),
):
    """Handle Slack interactive component payloads (block action button clicks).

    The Slack app's Interactivity Request URL must point here.
    Buttons should have action_id "approve" or "reject" with value set to the run_id.
    The approval is processed in the background so Slack's 3-second timeout is met.
    """
    body = await request.body()

    settings = get_settings()
    if settings.slack_signing_secret:
        timestamp = request.headers.get("X-Slack-Request-Timestamp", "")
        signature = request.headers.get("X-Slack-Signature", "")
        if not _verify_slack_signature(settings.slack_signing_secret, timestamp, body, signature):
            raise HTTPException(status_code=403, detail="Invalid Slack signature")

    form = await request.form()
    payload_str = form.get("payload") or ""
    try:
        payload = json.loads(payload_str)
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid payload")

    actions = payload.get("actions") or []
    if not actions:
        return JSONResponse(content={})

    action = actions[0]
    action_id: str = action.get("action_id", "")
    run_id: str = action.get("value", "")
    slack_user = payload.get("user", {})
    user_name: str = slack_user.get("name") or "someone"
    user_id: str = slack_user.get("id", "")
    channel_id: str = payload.get("channel", {}).get("id", "")
    message_ts: str = (
        payload.get("message", {}).get("ts", "")
        or payload.get("container", {}).get("message_ts", "")
    )

    if not run_id:
        raise HTTPException(status_code=400, detail="Missing run/case id in action value")

    # Approval-case buttons carry a case id, not a run id, and are handled on
    # their own path: one case can gate an agent's tool call with no run to
    # resume at all.
    if action_id in (APPROVAL_APPROVE_ACTION, APPROVAL_REJECT_ACTION, APPROVAL_VETO_ACTION):
        return await _slack_approval_action(
            action_id, run_id, user_name, user_id,
            channel_id, message_ts, background_tasks, container,
        )

    if action_id == "approve":
        update_text = f"✅ Approved by {user_name}"
    elif action_id == "reject":
        update_text = f"🚫 Rejected by {user_name}"
    else:
        logger.warning("slack_interactive: unknown action_id '%s'", action_id)
        return JSONResponse(content={})

    # Queue the thread reply BEFORE the resume task. BackgroundTasks runs
    # tasks sequentially, and the resume task can block for as long as the
    # next node takes (e.g. an `execute` step waiting on OpenHands), so the
    # thread reply must be queued first or it will be delayed indefinitely.
    settings = get_settings()
    if settings.slack_bot_token and channel_id and message_ts:
        background_tasks.add_task(
            post_slack_thread_reply,
            settings.slack_bot_token,
            channel_id,
            message_ts,
            update_text,
        )

    if action_id == "approve":
        background_tasks.add_task(
            _do_approve, run_id, container,
            approver_slack_id=user_id,
            approver_name=user_name,
            approver_id=user_id,
            approver_source="slack",
        )
    else:
        background_tasks.add_task(
            _do_reject, run_id, None, container,
            approver_name=user_name,
            approver_id=user_id,
            approver_source="slack",
        )

    return JSONResponse(content={
        "replace_original": True,
        "text": update_text,
        "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": update_text}}],
    })


async def _slack_approval_action(
    action_id: str,
    case_id: str,
    user_name: str,
    user_id: str,
    channel_id: str,
    message_ts: str,
    background_tasks: BackgroundTasks,
    container: ApplicationContainer,
) -> JSONResponse:
    """Handle an Approve / Reject / Cancel click on an approval-case message.

    The work is queued rather than awaited for the same reason the approval
    buttons queue theirs: approving resumes a graph, and Slack gives an
    interactive endpoint three seconds before it shows the user a timeout.
    """
    if action_id == APPROVAL_VETO_ACTION:
        update_text = f"🛑 Cancelled by {user_name}"
    elif action_id == APPROVAL_APPROVE_ACTION:
        update_text = f"✅ Deletion approved by {user_name}"
    else:
        update_text = f"🚫 Deletion rejected by {user_name}"

    settings = get_settings()
    if settings.slack_bot_token and channel_id and message_ts:
        background_tasks.add_task(
            post_slack_thread_reply,
            settings.slack_bot_token, channel_id, message_ts, update_text,
        )

    if action_id == APPROVAL_VETO_ACTION:
        service = getattr(container, "approval_service", None)
        if service is not None:
            background_tasks.add_task(service.veto, case_id, by=user_name)
    else:
        background_tasks.add_task(
            _decide_approval_case,
            case_id,
            action_id == APPROVAL_APPROVE_ACTION,
            container,
            user_name,
            user_id,
            "",
        )

    return JSONResponse(content={
        "replace_original": True,
        "text": update_text,
        "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": update_text}}],
    })


# ── Slack Events API endpoint (thread replies resume ask_context) ──────────────

def _parse_slack_answers(text: str, n_questions: int) -> dict[str, str]:
    """Parse a Slack thread reply into {str(index): answer} for ask_context.

    Accepts numbered lines ("1. answer", "2) answer") or plain lines in order.
    """
    lines = [l.strip() for l in text.splitlines() if l.strip()]
    # Try to detect numbered answers: lines starting with digits
    numbered = [(int(m.group(1)) - 1, re.sub(r"^\d+[.)]\s*", "", l))
                for l in lines if (m := re.match(r"^(\d+)[.)]\s*", l))]
    if numbered:
        answers = {str(i): "" for i in range(n_questions)}
        for idx, ans in numbered:
            if 0 <= idx < n_questions:
                answers[str(idx)] = ans
        return answers
    # Plain lines — map in order
    return {str(i): lines[i] if i < len(lines) else "" for i in range(max(n_questions, 1))}


@router.post("/slack/events")
async def slack_events(
    request: Request,
    background_tasks: BackgroundTasks,
    container: ApplicationContainer = Depends(get_container),
):
    """Handle Slack Events API callbacks.

    Configured in the Slack app's Event Subscriptions as the Request URL.
    Subscribes to ``message.channels`` (or ``message.groups`` for private channels).
    Thread replies under an ask_context message resume the paused run.
    """
    body = await request.body()

    settings = get_settings()
    if settings.slack_signing_secret:
        timestamp = request.headers.get("X-Slack-Request-Timestamp", "")
        signature = request.headers.get("X-Slack-Signature", "")
        if not _verify_slack_signature(settings.slack_signing_secret, timestamp, body, signature):
            raise HTTPException(status_code=403, detail="Invalid Slack signature")

    try:
        data = json.loads(body)
    except Exception:
        raise HTTPException(status_code=400, detail="Invalid JSON")

    # Slack sends a one-time verification challenge when the URL is first configured
    if data.get("type") == "url_verification":
        return JSONResponse({"challenge": data.get("challenge")})

    if data.get("type") != "event_callback":
        return JSONResponse({})

    event = data.get("event", {})

    # Only handle thread replies to messages (not root-level posts, edits, or bot messages)
    if event.get("type") != "message" or event.get("subtype") or event.get("bot_id"):
        return JSONResponse({})

    thread_ts: str | None = event.get("thread_ts")
    msg_ts: str | None = event.get("ts")
    if not thread_ts or thread_ts == msg_ts:
        return JSONResponse({})  # root-level message, not a reply

    # Look up the paused run whose ask_context message has this thread_ts
    run = await container.run_repository.find_by_ask_context_ts(thread_ts)
    if not run:
        return JSONResponse({})

    # Get question count from the interrupt payload
    runner = container.runner_for_run(run)
    n_questions = 1
    if runner:
        try:
            snap = await runner.graph.aget_state({"configurable": {"thread_id": run.id}})
            questions_list = None
            for task in snap.tasks:
                for intr in task.interrupts:
                    if isinstance(intr.value, dict) and intr.value.get("type") == "ask_context":
                        questions_list = intr.value.get("questions")
                        break
                if questions_list is not None:
                    break
            # LangGraph 0.5+: interrupts live on snap.interrupts, not snap.tasks[].interrupts
            if questions_list is None:
                for intr in getattr(snap, "interrupts", ()):
                    if isinstance(intr.value, dict) and intr.value.get("type") == "ask_context":
                        questions_list = intr.value.get("questions")
                        break
            if questions_list is not None:
                n_questions = max(len(questions_list), 1)
        except Exception:
            pass
    # Fallback: read from persisted __interrupt__ chunk (survives pod restarts)
    if n_questions == 1:
        raw = (run.step_outputs or {}).get("__interrupt__")
        if isinstance(raw, list):
            for item in raw:
                val = item.get("value") if isinstance(item, dict) else None
                if isinstance(val, dict) and val.get("type") == "ask_context":
                    qs = val.get("questions")
                    if qs:
                        n_questions = max(len(qs), 1)
                        break

    text: str = event.get("text", "").strip()
    answers = _parse_slack_answers(text, n_questions)

    logger.info("run %s: resuming ask_context via Slack thread reply (n=%d)", run.id, n_questions)

    if runner is None:
        logger.warning("run %s: no runner found for Slack ask_context resume", run.id)
        return JSONResponse({})

    background_tasks.add_task(
        _resume_ask_context, run, runner, answers, container, settings.base_url
    )
    return JSONResponse({})


async def _resume_ask_context(run: Any, runner: Any, answers: dict, container: ApplicationContainer, base_url: str) -> None:
    run.status = "running"
    run.touch()
    await container.run_repository.update(run)

    # LangGraph 1.x multi-interrupt limitation: when an agent node raises two
    # consecutive interrupts (first waiting_agent to suspend while the K8s pod
    # runs, then ask_context when meta-LLM needs clarification), Command(resume=
    # answers) is consumed by the FIRST interrupt (waiting_agent) on the next
    # node re-run — so the agent receives {} output instead of the user's answers.
    #
    # Fix for agent steps: instead of using Command(resume=answers), we
    # (a) rewind the LangGraph checkpoint to just after the last completed step
    #     before the agent node (via aupdate_state), injecting _clarification_answers
    #     into state, and (b) re-invoke the graph normally.  The agent node will
    #     then spawn a fresh agent pod that receives clarification_context in its
    #     input, do the research with the user's answers, and return proper output.
    config = {"configurable": {"thread_id": run.id}}
    current_step_def = next(
        (s for s in runner.steps if s["id"] == run.current_step), None
    )
    is_agent_step = (
        current_step_def is not None
        and current_step_def.get("type") in ("langgraph-agent", "claude-agent")
    )

    if is_agent_step:
        # Reconstruct accumulated state from completed steps before the agent step
        accumulated: dict[str, Any] = {"request": run.user_request}
        for step in runner.steps:
            if step["id"] == run.current_step:
                break
            if (run.step_statuses or {}).get(step["id"]) in ("finished", "skipped"):
                output = (run.step_outputs or {}).get(step["id"])
                if output and isinstance(output, dict):
                    accumulated.update(output)
        # Fold in any internal state keys (e.g. _conv_map, _openhands_conv_*)
        for k, v in (run.state or {}).items():
            if k.startswith("_") and k not in ("_clarification_answers",) and v is not None:
                accumulated.setdefault(k, v)
        accumulated["_clarification_answers"] = answers

        # Find the last step that completed before the agent step
        last_done: str | None = None
        for step in runner.steps:
            if step["id"] == run.current_step:
                break
            if (run.step_statuses or {}).get(step["id"]) in ("finished", "skipped"):
                last_done = step["id"]

        if last_done:
            await runner.graph.aupdate_state(config, accumulated, as_node=last_done)
        else:
            await runner.graph.aupdate_state(config, accumulated)

        logger.info(
            "run %s: ask_context answered — rewound checkpoint to '%s', "
            "injected _clarification_answers, re-running agent step '%s'",
            run.id, last_done, run.current_step,
        )
        await stream_graph_to_pause(
            runner, run, container.run_repository,
            None,
            base_url=base_url,
        )
        return

    # Non-agent steps (ask_context as a standalone step): normal resume path.
    await stream_graph_to_pause(
        runner, run, container.run_repository,
        Command(resume=answers),
        base_url=base_url,
    )
