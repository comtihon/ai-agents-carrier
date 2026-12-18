"""examples/workflows/failed-build-fix.yaml: failed Actions run on main -> agent fix -> Slack."""
from __future__ import annotations

from unittest.mock import MagicMock

import pytest

from tests.examples.harness import (
    GITHUB_TOKEN,
    HttpStub,
    fake_llm,
    load_examples,
    posted_texts,
    ran,
    run_repository,
    start,
    webhook_state,
)

JOBS_URL = "https://api.github.com/repos/acme/backend/actions/runs/9001/jobs"
PR = "https://github.com/acme/backend/pull/77"


def workflow_run_event(conclusion: str = "failure", branch: str = "main", action: str = "completed") -> dict:
    """The parts of GitHub's `workflow_run` webhook payload the workflow reads."""
    return {
        "action": action,
        "workflow_run": {
            "id": 9001, "name": "CI", "conclusion": conclusion, "head_branch": branch,
            "head_sha": "5f1c0de", "html_url": "https://github.com/acme/backend/actions/runs/9001",
        },
        "repository": {"name": "backend", "full_name": "acme/backend", "owner": {"login": "acme"}},
    }


JOBS = {"total_count": 3, "jobs": [
    {"name": "lint", "conclusion": "success", "html_url": "https://github.com/j/1",
     "steps": [{"name": "ruff", "conclusion": "success"}]},
    {"name": "unit-tests", "conclusion": "failure", "html_url": "https://github.com/j/2",
     "steps": [{"name": "checkout", "conclusion": "success"}, {"name": "pytest", "conclusion": "failure"}]},
    {"name": "docker", "conclusion": "skipped", "html_url": "https://github.com/j/3", "steps": []},
]}


def _runner(http: HttpStub, datasources, repo):
    http.on("GET", JOBS_URL, JOBS)
    runner = load_examples(fake_llm("unused"), MagicMock(), repo).get("failed-build-fix")
    datasources.attach(runner)
    return runner


async def test_failed_main_build_gets_a_fix_pr_and_a_slack_message(http, datasources, agents, slack) -> None:
    repo = run_repository()
    runner = _runner(http, datasources, repo)
    agents.replies["build-fixer"] = {"pr_url": PR, "root_cause": "test_invoice relied on dict order"}

    run = await start(runner, repo, webhook_state(workflow_run_event()))

    assert run.status == "completed"
    assert ran(run) >= {"failed_jobs", "task", "fix", "announce_fix"}
    assert "announce_no_fix" not in ran(run)
    # The Actions API was read with the bound token, only failed jobs were kept.
    call, = http.sent("GET", JOBS_URL)
    assert call.headers["authorization"] == f"Bearer {GITHUB_TOKEN}"
    assert run.state["failed_jobs"] == [
        {"name": "unit-tests", "url": "https://github.com/j/2", "failed_steps": ["pytest"]},
    ]
    # The agent got a task naming the failed job and step, plus the jobs list.
    (agent_id, agent_input), = agents.calls
    assert agent_id == "build-fixer"
    assert set(agent_input) == {"task", "failed_jobs"}
    assert "unit-tests (failed steps: pytest)" in agent_input["task"]
    assert "5f1c0de" in agent_input["task"]
    (channel, text), = posted_texts(slack)
    assert channel == "C0CIBUILDS"
    assert PR in text and "dict order" in text
    assert not http.unmatched


@pytest.mark.parametrize("event", [
    workflow_run_event(conclusion="success"),
    workflow_run_event(branch="feature/x"),
    workflow_run_event(action="requested", conclusion=None),
], ids=["green-build", "other-branch", "not-finished"])
async def test_runs_that_are_not_failures_on_main_end_quietly(event, http, datasources, agents, slack) -> None:
    repo = run_repository()
    runner = _runner(http, datasources, repo)

    run = await start(runner, repo, webhook_state(event))

    assert run.status == "completed"
    # Nothing after the switch ran. (A switch writes no state, so the run
    # reports it as "skipped" even when it routed.)
    assert run.step_statuses["only_failures"] == "skipped"
    assert {s for s, st in run.step_statuses.items() if st == "pending"} == {
        "failed_jobs", "task", "fix", "announce_fix", "announce_no_fix",
    }
    assert not http.requests and not agents.calls
    slack.post_message.assert_not_awaited()


async def test_agent_giving_up_is_announced(http, datasources, agents, slack) -> None:
    repo = run_repository()
    runner = _runner(http, datasources, repo)
    agents.replies["build-fixer"] = {"root_cause": "Flaky: the package registry timed out; re-run the job."}

    run = await start(runner, repo, webhook_state(workflow_run_event()))

    assert run.status == "completed"
    assert "announce_no_fix" in ran(run) and "announce_fix" not in ran(run)
    (_, text), = posted_texts(slack)
    assert "did not open a fix" in text and "registry timed out" in text
