"""Agent step outcome without the meta-LLM, and how step/run status show it.

The cases behind it (carrier.zulassungspilot.de, use_meta_llm off):
- an agent whose only MCP server failed to start answered in prose that it
  could do nothing; the step was "finished" and the run "completed";
- a failed agent step with ignore_errors looked "finished", and the sentry
  steps after it stored nothing (`comment` showed a null output) or ran with
  an empty issue id;
- an agent step's user_template never reached the agent.
"""
from __future__ import annotations

from typing import Any
from unittest.mock import MagicMock, patch

import pytest
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

from app.api.routes.workflows import _build_steps
from app.domain.models.agent_definition import AgentDefinition
from app.domain.models.graph_run import GraphRun, run_outcome
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner, stream_graph_to_pause
from app.infrastructure.tools.mcp_client import McpToolsProvider
from app.steps import agent_executor
from app.steps import agent_outcome as oc
from app.steps.agent_outcome import AgentStepFailed

MCP_FAILED_PROSE = (
    "MCP server github failed to start, so I have no GitHub tools. I couldn't do any of the "
    "three steps (branch, commit, push).\n\nSTEP_STATUS: failed: MCP server github failed to start"
)

ROLE = AgentDefinition(id="coder", default_runtime="k8s", protocol="acp", agent_input={"system_prompt": "code"})
ON_RUNNER = {"kind": "runner", "runner_id": "rnr-1"}


# ─── agent_outcome rules ─────────────────────────────────────────────────────


def test_marker_line_is_read_and_stripped():
    out, status, reason = oc.extract_status({"result": MCP_FAILED_PROSE})
    assert status == "failed"
    assert reason == "MCP server github failed to start"
    assert "STEP_STATUS" not in out["result"]


@pytest.mark.parametrize("line", ["STEP_STATUS: ok", "**STEP_STATUS:** ok", "> STEP_STATUS: OK"])
def test_ok_marker_variants(line):
    _, status, _ = oc.extract_status({"result": f"done.\n{line}"})
    assert status == "ok"


def test_structured_status_wins_over_marker():
    _, status, reason = oc.extract_status({"result": "STEP_STATUS: ok", "step_status": "failed", "step_error": "no PR"})
    assert (status, reason) == ("failed", "no PR")


def test_structured_json_with_trailing_marker_still_parses_for_field_detection():
    from app.steps.acp_executor import has_expected_fields, reports_failure

    text = '{"pr_url": "https://x/pull/1"}\nSTEP_STATUS: ok'
    assert has_expected_fields(text, ["pr_url"])
    assert reports_failure(MCP_FAILED_PROSE)
    assert not reports_failure(text)


@pytest.mark.parametrize("raw,why", [
    ({"result": "partial", "stop_reason": "refusal"}, "stop reason 'refusal'"),
    ({"result": "partial", "stop_reason": "max_turn_requests"}, "stop reason 'max_turn_requests'"),
    ({"result": "(no output)", "token_usage": {"output_tokens": 3}}, "no output"),
    ({"result": "  "}, "no output"),
])
def test_deterministic_failures(raw, why):
    assert why in (oc.deterministic_failure({"id": "s"}, raw, None, None) or "")


def test_success_criteria_mapping():
    criteria = {"required": ["pr_url"], "equals": {"state": "open"}, "matches": {"pr_url": r"/pull/\d+$"}}
    ok = {"pr_url": "https://github.com/a/b/pull/7", "state": "OPEN"}
    assert oc.check_criteria(criteria, ok) == []
    problems = oc.check_criteria(criteria, {"pr_url": "", "state": "closed"})
    assert any("'pr_url' is missing or empty" in p for p in problems)
    assert any("'state'" in p for p in problems)
    assert oc.check_criteria("free text for the meta-LLM", {}) == []
    assert oc.criteria_text({"required": ["x"], "llm": "be good"}) == "be good"


def test_invalid_success_criteria_fails_the_definition():
    assert oc.validate_criteria_definition({"requird": ["x"]})
    assert oc.validate_criteria_definition({"matches": {"x": "("}})
    with pytest.raises(ValueError, match="success_criteria"):
        _runner([{"id": "a", "type": "claude-agent", "agent_id": "x", "success_criteria": {"bogus": 1}}])


def test_result_protocol_is_in_every_agent_step_prompt():
    from tests.unit.test_agent_executor_output import _make_agent_def, _make_settings

    plain = agent_executor._build_agent_config(_make_agent_def("Role."), _make_settings(), step={"id": "s", "output_key": "o"})
    assert "STEP_STATUS: failed" in plain["system_prompt"]
    structured = agent_executor._build_agent_config(
        _make_agent_def("Role."), _make_settings(), step={"id": "s", "output_mapping": {"pr_url": "pr_url"}},
    )
    assert "step_status" in structured["system_prompt"]


# ─── execute_agent_step, meta-LLM off ────────────────────────────────────────


async def _execute(step: dict[str, Any], result: dict[str, Any], monkeypatch, state: dict | None = None,
                   seen: dict | None = None) -> dict[str, Any]:
    async def fake_acp(**kw):
        if seen is not None:
            seen.update(kw)
        return dict(result)

    monkeypatch.setattr("app.steps.acp_executor.run_acp_agent", fake_acp)

    class Backend:
        async def get(self, _id):
            return ROLE

    return await agent_executor.execute_agent_step(
        {"agent_id": "coder", "runtime": ON_RUNNER, **step}, state or {"request": "smoke test"}, Backend(),
        "run-1", "http://carrier", settings=agent_executor.get_settings(), use_meta_llm=False,
        task_text=(state or {}).get("__task__"),
    )


async def test_agent_reporting_failure_in_prose_fails_the_step(monkeypatch):
    with pytest.raises(AgentStepFailed, match="MCP server github failed to start") as info:
        await _execute({"id": "push", "output_key": "push_out"}, {"result": MCP_FAILED_PROSE}, monkeypatch)
    assert info.value.mapped_result["push_out"].startswith("MCP server github failed")


async def test_agent_needing_a_person_fails_the_step_marked_needs_human(monkeypatch):
    text = "Pushed the code.\nSTEP_STATUS: needs_human: grant the app Workflows write or push ci.yml by hand"
    with pytest.raises(AgentStepFailed, match="needs a person: grant the app Workflows write") as info:
        await _execute({"id": "push", "output_key": "push_out"}, {"result": text}, monkeypatch)
    assert info.value.needs_human is True


async def test_plain_failure_is_not_marked_needs_human(monkeypatch):
    with pytest.raises(AgentStepFailed) as info:
        await _execute({"id": "push", "output_key": "push_out"}, {"result": MCP_FAILED_PROSE}, monkeypatch)
    assert info.value.needs_human is False


def test_result_protocol_offers_needs_human():
    assert "STEP_STATUS: needs_human:" in oc.result_protocol(False)
    assert '"needs_human"' in oc.result_protocol(True)
    _, status, reason = oc.extract_status({"step_status": "needs_human", "step_error": "grant X"})
    assert status in oc.NEEDS_HUMAN_STATUSES and "needs a person: grant X" in oc.deterministic_failure(
        {"id": "s"}, {"result": "x"}, status, reason)


async def test_refused_turn_fails_the_step(monkeypatch):
    with pytest.raises(AgentStepFailed, match="refusal"):
        await _execute({"id": "s", "output_key": "o"}, {"result": "I can't help", "stop_reason": "refusal"}, monkeypatch)


async def test_missing_output_mapping_field_fails_the_step(monkeypatch):
    step = {"id": "fix", "output_mapping": {"pr_url": "pr_url", "summary": "fix_summary"}}
    with pytest.raises(AgentStepFailed, match=r"missing required field\(s\) \['pr_url'\]") as info:
        await _execute(step, {"result": '{"summary": "could not reproduce"}'}, monkeypatch)
    assert info.value.mapped_result == {"fix_summary": "could not reproduce"}


async def test_success_criteria_required_narrows_the_mapping(monkeypatch):
    step = {"id": "fix", "output_mapping": {"pr_url": "pr_url", "summary": "fix_summary"},
            "success_criteria": {"required": ["summary"]}}
    out = await _execute(step, {"result": '{"summary": "nothing to fix"}'}, monkeypatch)
    assert out["fix_summary"] == "nothing to fix"


async def test_success_criteria_on_prose(monkeypatch):
    step = {"id": "s", "output_key": "o", "success_criteria": {"matches": {"result": r"github\.com/.+/pull/\d+"}}}
    with pytest.raises(AgentStepFailed, match="success_criteria not met"):
        await _execute(step, {"result": "Done, pushed to main."}, monkeypatch)
    out = await _execute(step, {"result": "PR: https://github.com/a/b/pull/3\nSTEP_STATUS: ok"}, monkeypatch)
    assert out["o"] == "PR: https://github.com/a/b/pull/3"


async def test_successful_agent_still_finishes(monkeypatch):
    out = await _execute({"id": "s", "output_mapping": {"pr_url": "pr_url"}},
                         {"result": '```json\n{"pr_url": "https://x/pull/1", "step_status": "ok"}\n```'}, monkeypatch)
    assert out["pr_url"] == "https://x/pull/1"


async def test_user_template_is_the_agents_task(monkeypatch):
    seen: dict = {}
    state = {"request": "smoke test", "trigger_payload": {"big": "x"}, "__task__": "Fix issue PROJ-1"}
    await _execute({"id": "s", "output_key": "o"}, {"result": "done"}, monkeypatch, state=state, seen=seen)
    assert seen["input_data"] == {"request": "Fix issue PROJ-1"}


async def test_user_template_rendered_by_the_node():
    runner = _runner([{"id": "t", "type": "sentry_trigger", "output_key": "issue"},
                      {"id": "s", "type": "claude-agent", "agent_id": "x", "output_key": "o",
                       "user_template": "Fix {issue.short_id}"}])
    seen: dict = {}

    async def _exec(*args, **kwargs):
        seen.update(kwargs)
        return {"o": "ok"}

    with patch("app.steps.agent_executor.execute_agent_step", new=_exec), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        await runner.graph.ainvoke({"request": "smoke test", "trigger_payload": {"short_id": "P-1"}},
                                   config={"configurable": {"thread_id": "t"}})
    assert seen["task_text"] == "Fix P-1"


# ─── step and run status ─────────────────────────────────────────────────────


class _Repo:
    def __init__(self, run: GraphRun) -> None:
        self.run = run

    async def update(self, run: GraphRun) -> None:
        self.run = run

    async def get(self, _rid: str) -> GraphRun:
        return self.run


class _SentryClient:
    def __init__(self) -> None:
        self.calls: list[tuple] = []

    async def comment(self, issue_id, text):
        self.calls.append(("comment", issue_id, text))
        return {"id": "c1", "data": {"text": text}}

    async def get_issue(self, issue_id):
        self.calls.append(("get_issue", issue_id))
        return {"id": issue_id}


class _Sentry:
    def __init__(self) -> None:
        self.c = _SentryClient()

    async def client(self):
        return self.c


def _runner(steps: list[dict]) -> YamlGraphRunner:
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    runner = YamlGraphRunner(
        {"id": "wf", "steps": steps},
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
    )
    runner._agent_backend = MagicMock()
    runner._sentry = _Sentry()
    return runner


async def _stream(runner: YamlGraphRunner, state: dict, run_id: str = "r1") -> GraphRun:
    run = GraphRun(id=run_id, graph_id="wf", status="running",
                   step_statuses={s["id"]: "pending" for s in runner.steps})
    with patch("app.services.agent_cleanup.cleanup_run_agents", new=_noop):
        await stream_graph_to_pause(runner, run, _Repo(run), state)
    return run


async def _noop(*_a, **_k) -> None:
    return None


SENTRY_FIX = [
    {"id": "trigger", "type": "sentry_trigger", "output_key": "issue"},
    {"id": "fix", "type": "claude-agent", "agent_id": "x", "ignore_errors": True,
     "output_mapping": {"pr_url": "pr_url", "summary": "fix_summary"}},
    {"id": "get", "type": "sentry", "operation": "get_issue"},
    {"id": "comment", "type": "sentry", "operation": "comment", "text": "fix: {fix_summary}"},
]


async def test_ignored_agent_failure_marks_step_failed_and_run_completed_with_errors():
    runner = _runner(SENTRY_FIX)

    async def _exec(*_a, **_k):
        raise AgentStepFailed("[step 'fix'] missing pr_url", reason="missing pr_url",
                              mapped_result={"fix_summary": "could not reproduce"})

    with patch("app.steps.agent_executor.execute_agent_step", new=_exec), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        run = await _stream(runner, {"request": "x", "trigger_payload": {"issue_id": "4711"}})

    assert run.status == "completed"
    assert run.step_statuses == {"trigger": "finished", "fix": "failed", "get": "finished", "comment": "finished"}
    assert run_outcome(run) == "completed_with_errors"
    # The issue id came from the trigger's own output_key, and both sentry
    # results were stored (a step without output_key used to lose them).
    assert run.step_outputs["get"]["get"]["issue_id"] == "4711"
    assert run.step_outputs["comment"]["comment"]["result"]["id"] == "c1"
    assert run.state["fix_summary"] == "could not reproduce"
    steps = {s["id"]: s for s in _build_steps(runner.steps, run)}
    assert steps["fix"]["status"] == "failed"
    assert steps["fix"]["error"] == "[step 'fix'] missing pr_url"
    assert steps["fix"]["status_reason"] == "[step 'fix'] missing pr_url"
    assert "__step_error__" not in (steps["fix"]["output"] or {})
    assert steps["comment"]["output"]["comment"]["ok"] is True


async def test_sentry_without_issue_says_why_and_fails_visibly():
    runner = _runner([
        {"id": "trigger", "type": "sentry_trigger"},
        {"id": "get", "type": "sentry", "operation": "get_issue", "ignore_errors": True},
    ])
    run = await _stream(runner, {"request": "started by hand"})
    assert run.step_statuses["get"] == "failed"
    out = run.step_outputs["get"]["get"]
    assert out["ok"] is False and "no Sentry issue id" in out["error"]
    assert run_outcome(run) == "completed_with_errors"
    assert runner._sentry.c.calls == []


async def test_skipped_step_has_a_reason():
    runner = _runner([
        {"id": "get", "type": "sentry", "operation": "get_issue", "issue_id": "1", "when": "go"},
    ])
    run = await _stream(runner, {"request": "x"})
    assert run.step_statuses["get"] == "skipped"
    step = _build_steps(runner.steps, run)[0]
    assert step["status_reason"] == "skipped: when 'go' was falsy"
    assert run_outcome(run) == "succeeded"


async def test_agent_exception_without_ignore_errors_fails_the_run():
    runner = _runner([{"id": "push", "type": "claude-agent", "agent_id": "x", "output_key": "o"}])

    async def _exec(*_a, **_k):
        raise RuntimeError("[step 'push'] machine 'm' is offline")

    with patch("app.steps.agent_executor.execute_agent_step", new=_exec), \
            patch("app.application.visibility.granted_for_workflow", new=lambda backend, wf: backend):
        run = await _stream(runner, {"request": "x"})
    assert run.status == "failed"
    assert run.step_statuses["push"] == "failed"
    assert run_outcome(run) == "failed"


async def test_missing_agent_backend_is_a_failure_not_a_finish():
    runner = _runner([{"id": "push", "type": "claude-agent", "agent_id": "x", "output_key": "o"}])
    runner._agent_backend = None
    run = await _stream(runner, {"request": "x"})
    assert run.step_statuses["push"] == "failed"
    assert run.status == "failed"
