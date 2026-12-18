"""examples/workflows/jira-ticket-to-pr.yaml: Jira poll -> agent implements -> PR on the ticket."""
from __future__ import annotations

import json

from tests.examples.harness import (
    McpStub,
    fake_llm,
    load_examples,
    ran,
    run_repository,
    start,
)

PR = "https://github.com/acme/backend/pull/301"


def _text(value: object) -> list[dict]:
    """An MCP tool result as langchain-mcp-adapters returns it: text content blocks."""
    return [{"type": "text", "text": json.dumps(value)}]


SEARCH_HIT = _text({"total": 2, "issues": [
    {"key": "APP-42", "summary": "Export invoices as CSV",
     "description": "Add a CSV export button to the invoice list.", "labels": ["ai"]},
    {"key": "APP-43", "summary": "Later ticket", "description": ""},
]})


def _cron_state() -> dict:
    # What the cron scheduler seeds a run with.
    return {"request": "Jira poll at 2026-12-16T09:15:00+00:00",
            "trigger_info": {"type": "cron", "triggered_at": "2026-12-16T09:15:00+00:00"}}


def _runner(mcp: McpStub, repo):
    for tool in ("jira_transition_issue", "jira_add_comment"):
        mcp.add(tool, _text({"success": True}))
    return load_examples(fake_llm("unused"), mcp.provider, repo).get("jira-ticket-to-pr")


async def test_ready_ticket_is_claimed_implemented_and_moved_to_review(mcp, agents) -> None:
    repo = run_repository()
    mcp.add("jira_search", SEARCH_HIT)
    runner = _runner(mcp, repo)
    agents.replies["implementer"] = {"pr_url": PR, "summary": "CSV export with tests."}

    run = await start(runner, repo, _cron_state())

    assert run.status == "completed"
    assert ran(run) >= {"search", "pick", "claim", "task", "implement", "comment_pr", "to_review"}
    assert not ran(run) & {"comment_blocked", "back_to_todo"}
    search, = mcp.inputs("jira_search")
    assert 'status = "Ready for AI"' in search["jql"]
    # Oldest ticket only: claimed (In Progress), then moved to review (In Review).
    assert mcp.inputs("jira_transition_issue") == [
        {"issue_key": "APP-42", "transition_id": "21", "comment": "Carrier picked this up."},
        {"issue_key": "APP-42", "transition_id": "31"},
    ]
    comment, = mcp.inputs("jira_add_comment")
    assert comment["issue_key"] == "APP-42" and PR in comment["comment"]
    (agent_id, agent_input), = agents.calls
    assert agent_id == "implementer"
    assert agent_input["ticket"]["key"] == "APP-42"
    assert "Export invoices as CSV" in agent_input["task"]
    assert "Add a CSV export button" in agent_input["task"]


async def test_empty_queue_ends_without_touching_jira_or_agents(mcp, agents) -> None:
    repo = run_repository()
    mcp.add("jira_search", _text({"total": 0, "issues": []}))
    runner = _runner(mcp, repo)

    run = await start(runner, repo, _cron_state())

    assert run.status == "completed"
    assert run.state["ticket"] == {"found": False}
    assert not agents.calls
    assert not mcp.inputs("jira_transition_issue") and not mcp.inputs("jira_add_comment")


async def test_ticket_the_agent_cannot_do_goes_back_with_a_reason(mcp, agents) -> None:
    repo = run_repository()
    mcp.add("jira_search", SEARCH_HIT)
    runner = _runner(mcp, repo)
    agents.replies["implementer"] = {"summary": "Which CSV columns? The ticket does not say."}

    run = await start(runner, repo, _cron_state())

    assert run.status == "completed"
    assert {"comment_blocked", "back_to_todo"} <= ran(run)
    assert "to_review" not in ran(run)
    comment, = mcp.inputs("jira_add_comment")
    assert "Which CSV columns?" in comment["comment"]
    assert mcp.inputs("jira_transition_issue")[-1] == {"issue_key": "APP-42", "transition_id": "11"}
