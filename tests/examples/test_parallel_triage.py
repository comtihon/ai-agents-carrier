"""examples/workflows/parallel-triage.yaml (and its child incident-war-room.yaml):
parallel classify / extract / owner lookup -> join -> severity switch -> approval -> child workflow."""
from __future__ import annotations

import asyncio
from unittest.mock import MagicMock

from tests.examples.harness import (
    APPROVALS_CHANNEL,
    HttpStub,
    decide,
    fake_llm,
    load_examples,
    posted_texts,
    ran,
    run_repository,
    start,
    webhook_state,
)

CATALOG = "https://backstage.example.com/api/catalog/entities/by-name/component/default/checkout"
INCIDENT = {
    "title": "Checkout returns 500 for all card payments",
    "service": "checkout",
    "description": "Error rate 92% on POST /pay since 09:12.",
    "url": "https://grafana.example.com/d/checkout",
    "started_at": "2026-12-16T09:12:00Z",
}
ENTITY = {"metadata": {"name": "checkout", "annotations": {"slack.com/channel": "team-payments"}},
          "spec": {"owner": "team-payments"}}
BRIEF = "Impact: card payments down. Checks: deploys since 09:00, PSP status, error logs."


def _wire(http: HttpStub, severity: str, *, catalog_status: int = 200):
    http.on("GET", CATALOG, ENTITY if catalog_status == 200 else {"error": "NotFound"}, status=catalog_status)
    http.on("POST", "https://slack.com/api/chat.postMessage", {"ok": True, "ts": "1.1", "channel": APPROVALS_CHANNEL})
    llm = fake_llm(severity, BRIEF)
    repo = run_repository()
    registry = load_examples(llm, MagicMock(), repo)
    return registry.get("parallel-triage"), repo, llm


async def _background_runs() -> None:
    """Let fire-and-forget child runs (the `workflow` step) finish."""
    pending = [t for t in asyncio.all_tasks() if t is not asyncio.current_task()]
    if pending:
        await asyncio.wait(pending, timeout=10)


async def test_high_severity_escalates_to_war_room_after_approval(http, slack) -> None:
    runner, repo, llm = _wire(http, "High")

    run = await start(runner, repo, webhook_state(INCIDENT))

    # All three branches ran and were joined before the switch. (The join
    # writes no state, so the run reports it as "skipped".)
    assert {"classify", "extract", "owner_lookup", "assemble"} <= ran(run)
    assert run.step_statuses["triaged"] == "skipped"
    assert run.state["triage"] == {
        "severity": "high",
        "owner": {"team": "team-payments", "slack": "team-payments"},
        "title": INCIDENT["title"], "service": "checkout",
        "url": INCIDENT["url"], "started_at": INCIDENT["started_at"],
    }
    assert run.status == "waiting_approval" and run.current_step == "confirm_escalation"
    notify, = http.sent("POST", "https://slack.com/api/chat.postMessage")
    assert "Approve: https://carrier.test/api/v1/callbacks/" in HttpStub.json_body(notify)["text"]

    await decide(runner, run, repo, approved=True)
    await _background_runs()

    assert run.status == "completed"
    assert {"war_room", "summary"} <= ran(run)
    # The child run was created with the incident as its request ...
    child = repo.create.await_args.args[0]
    assert child.graph_id == "incident-war-room"
    assert child.id == run.state["war_room"]["child_run_id"]
    assert "Checkout returns 500" in child.user_request and "team-payments" in child.user_request
    # ... and ran to the end: its brief went to the war-room channel.
    assert child.status == "completed"
    assert ("C0WARROOM", f":rotating_light: *War room open*\n{BRIEF}") in posted_texts(slack)
    summary = [text for channel, text in posted_texts(slack) if channel == "C0INCIDENTS"]
    assert len(summary) == 1
    assert "*high*" in summary[0] and child.id in summary[0]
    # The classifier saw the incident.
    assert "Checkout returns 500" in llm.prompts[0][-1].content
    assert not http.unmatched


async def test_rejected_escalation_only_posts_the_summary(http, slack) -> None:
    runner, repo, _ = _wire(http, "high")

    run = await start(runner, repo, webhook_state(INCIDENT))
    await decide(runner, run, repo, approved=False, reason="Already handled by payments on-call")
    await _background_runs()

    assert run.status == "completed"
    assert "war_room" not in ran(run) and "summary" in ran(run)
    repo.create.assert_not_awaited()
    (channel, text), = posted_texts(slack)
    assert channel == "C0INCIDENTS" and "*high*" in text


async def test_low_severity_skips_approval(http, slack) -> None:
    runner, repo, _ = _wire(http, "low")

    run = await start(runner, repo, webhook_state(INCIDENT))

    assert run.status == "completed"
    assert "confirm_escalation" not in ran(run) and "summary" in ran(run)
    assert not http.sent("POST", "https://slack.com/api/chat.postMessage")
    (channel, text), = posted_texts(slack)
    assert channel == "C0INCIDENTS" and "*low*" in text


async def test_unknown_service_and_vague_llm_answer_still_triage(http, slack) -> None:
    """The catalog 404 and an off-format severity degrade to defaults, not a failed run."""
    runner, repo, _ = _wire(http, "Probably fine?", catalog_status=404)

    run = await start(runner, repo, webhook_state(INCIDENT))

    assert run.status == "completed"
    assert run.state["triage"]["severity"] == "medium"
    assert run.state["triage"]["owner"] == {"team": "unassigned", "slack": ""}
    (_, text), = posted_texts(slack)
    assert "Owner: unassigned" in text
