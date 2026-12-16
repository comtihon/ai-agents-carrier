"""examples/workflows/sentry-autofix.yaml: Sentry issue -> fix PR -> review -> resolved."""
from __future__ import annotations

from unittest.mock import AsyncMock, MagicMock

from app.infrastructure.sentry.client import SentryClient
from app.infrastructure.sentry.integration import SentryIntegration
from tests.examples.harness import (
    APPROVALS_CHANNEL,
    SENTRY_TOKEN,
    SLACK_TOKEN,
    HttpStub,
    decide,
    fake_llm,
    load_examples,
    ran,
    run_repository,
    start,
)

SENTRY = "https://sentry.io/api/0/organizations/acme"
ISSUE = {
    "issue_id": "4711", "short_id": "BACKEND-1A", "title": "ZeroDivisionError: division by zero",
    "culprit": "app.billing.invoice_total", "level": "error", "status": "unresolved",
    "project": "backend", "project_id": "9", "permalink": "https://acme.sentry.io/issues/4711/",
    "action": "created", "resource": "issue",
}
EVENT = {
    "eventID": "e1",
    "tags": [{"key": "release", "value": "backend@1.42.0"}, {"key": "environment", "value": "production"}],
    "entries": [{"type": "exception", "data": {"values": [{
        "type": "ZeroDivisionError", "value": "division by zero",
        "stacktrace": {"frames": [
            {"function": "handle", "filename": "app/api/invoices.py", "lineNo": 12},
            {"function": "invoice_total", "filename": "app/billing.py", "lineNo": 88},
        ]},
    }]}}],
}
PR = "https://github.com/acme/backend/pull/512"


def _sentry_api(http: HttpStub) -> None:
    http.on("GET", f"{SENTRY}/issues/4711/events/latest/", EVENT)
    http.on("POST", f"{SENTRY}/issues/4711/comments/", {"id": "c1"})
    http.on("PUT", f"{SENTRY}/issues/4711/", {"id": "4711", "status": "resolved"})
    http.on("POST", "https://slack.com/api/chat.postMessage", {"ok": True, "ts": "1.1", "channel": APPROVALS_CHANNEL})


def _runner(http: HttpStub, repo, llm_answer: str = "Reproduce BACKEND-1A ..."):
    _sentry_api(http)
    registry = load_examples(fake_llm(llm_answer), MagicMock(), repo)
    runner = registry.get("sentry-autofix")
    sentry = MagicMock(spec=SentryIntegration)
    sentry.client = AsyncMock(return_value=SentryClient("https://sentry.io", "acme", SENTRY_TOKEN))
    runner._sentry = sentry
    return runner


def _trigger_state() -> dict:
    # What POST /api/v1/sentry/webhook seeds a run with.
    return {"request": "Sentry issue BACKEND-1A", "trigger_payload": ISSUE,
            "trigger_info": {"source": "sentry", "action": "created"}}


async def test_approved_fix_is_linked_and_issue_resolved(http, agents) -> None:
    repo = run_repository()
    runner = _runner(http, repo)
    agents.replies["bugfixer"] = {"pr_url": PR, "summary": "Guard against empty invoices; regression test added."}

    run = await start(runner, repo, _trigger_state())

    # Paused for review, after the agent got the brief and the issue.
    assert run.status == "waiting_approval" and run.current_step == "review"
    (agent_id, agent_input), = agents.calls
    assert agent_id == "bugfixer"
    assert agent_input == {"task": "Reproduce BACKEND-1A ...", "issue": ISSUE}
    # The trace excerpt reached the LLM brief, innermost frame first.
    assert run.state["excerpt"]["trace"].splitlines()[:2] == [
        "ZeroDivisionError: division by zero", "  at invoice_total (app/billing.py:88)",
    ]
    assert run.state["excerpt"]["release"] == "backend@1.42.0"
    # The reviewer was asked in Slack, with working links and the bot token.
    notify, = http.sent("POST", "https://slack.com/api/chat.postMessage")
    body = HttpStub.json_body(notify)
    assert notify.headers["authorization"] == f"Bearer {SLACK_TOKEN}"
    assert body["channel"] == APPROVALS_CHANNEL
    assert PR in body["text"] and f"/api/v1/callbacks/{run.id}/approve" in body["text"]
    assert not http.sent("PUT", f"{SENTRY}/issues/4711/"), "nothing resolved before review"

    await decide(runner, run, repo, approved=True)

    assert run.status == "completed"
    assert {"link_pr"} <= ran(run) and not ran(run) & {"report_no_fix", "report_rejected"}
    comment, = http.sent("POST", f"{SENTRY}/issues/4711/comments/")
    assert PR in HttpStub.json_body(comment)["text"]
    resolve, = http.sent("PUT", f"{SENTRY}/issues/4711/")
    assert HttpStub.json_body(resolve) == {"status": "resolvedInNextRelease"}
    assert run.state["sentry_link"]["ok"] is True
    assert not http.unmatched


async def test_rejected_fix_is_reported_and_issue_left_open(http, agents) -> None:
    repo = run_repository()
    runner = _runner(http, repo)
    agents.replies["bugfixer"] = {"pr_url": PR, "summary": "Catch the exception."}

    run = await start(runner, repo, _trigger_state())
    await decide(runner, run, repo, approved=False, reason="Hides the bug instead of fixing it")

    # The graph runs to its end; the reject route then labels the run "rejected".
    assert run.status == "completed"
    assert "report_rejected" in ran(run) and "link_pr" not in ran(run)
    comment, = http.sent("POST", f"{SENTRY}/issues/4711/comments/")
    assert "Hides the bug instead of fixing it" in HttpStub.json_body(comment)["text"]
    assert not http.sent("PUT", f"{SENTRY}/issues/4711/")


async def test_agent_failure_is_commented_without_asking_anyone(http, agents) -> None:
    repo = run_repository()
    runner = _runner(http, repo)
    agents.replies["bugfixer"] = RuntimeError("runner did not come online within 600s")

    run = await start(runner, repo, _trigger_state())

    assert run.status == "completed"
    assert "report_no_fix" in ran(run) and "review" not in ran(run)
    assert not http.sent("POST", "https://slack.com/api/chat.postMessage")
    comment, = http.sent("POST", f"{SENTRY}/issues/4711/comments/")
    assert "runner did not come online" in HttpStub.json_body(comment)["text"]
    assert not http.sent("PUT", f"{SENTRY}/issues/4711/")

