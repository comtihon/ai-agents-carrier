"""The documented ``dependabot-fix`` pattern (docs/workflows.md) with a dynamic step,
run end to end on a fake dynamic result: output_mapping lifts approved/needs_human
to state, the dynamic step routes with a default, on_finish stays quiet on success."""
from __future__ import annotations

import re
from pathlib import Path
from unittest.mock import patch

import pytest
import yaml

from app.infrastructure.orchestration.dynamic.node import lifted_outputs, output_key
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from tests.test_on_finish import _go, _runner

DOCS = Path(__file__).resolve().parent.parent / "docs" / "workflows.md"


def _documented_workflow() -> dict:
    text = DOCS.read_text(encoding="utf-8")
    block = re.search(r"```yaml\n(id: dependabot-fix\n.*?)```", text, re.S)
    assert block, "dependabot-fix pattern missing from docs/workflows.md"
    return yaml.safe_load(block.group(1))


def _fake_dynamic(result: dict, fail: bool = False):
    """make_dynamic_node replacement: writes what the real node writes for *result*."""

    def make(runner, step):
        async def node(state: dict) -> dict:
            update = {output_key(step): result, **lifted_outputs(step, result)}
            if fail:
                update.update({"__failed_step__": step["id"], "error": result.get("error")})
            return update

        return node

    return make


async def _run(result: dict, fail: bool = False):
    wf = _documented_workflow()
    steps = [s for s in wf["steps"] if s["id"] != "trigger"]
    with patch("app.infrastructure.orchestration.dynamic.node.make_dynamic_node", _fake_dynamic(result, fail)):
        runner, client = await _runner(steps, finish=wf["on_finish"])  # nodes are built here
        run = await _go(runner)
    return run, client


def test_the_documented_pattern_is_a_valid_graph():
    wf = _documented_workflow()
    YamlGraphRunner(wf, llm=None, mcp_tools_provider=None)  # builds: routes + mapping accepted


async def test_approved_releases_claim_and_labels_without_any_comment():
    run, client = await _run({"status": "completed", "summary": "fixed", "error": None, "jobs": {}})
    assert run.status == "completed", run.state.get("error")
    assert run.state["approved"] is True and run.state["needs_human"] is False
    assert "carrier-approved" in str(client.labelled) and "carrier-needs-human" not in str(client.labelled)
    assert [x[2] for x in client.unlabelled] == ["carrier-fixing"]  # release_on_approve only
    assert client.comments == []
    assert run.state["_on_finish"]["steps"]["release_claim"]["status"] == "skipped"


async def test_needs_human_posts_the_question_labels_and_releases_the_claim_without_a_generic_comment():
    result = {"status": "needs_human", "summary": "", "error": None, "jobs": {},
              "needs_human": True, "needs_human_question": "Which API to keep?", "approved": False}
    run, client = await _run(result)
    assert run.status == "completed"  # the run itself ends cleanly; the flag is in state
    assert run.state["needs_human"] is True and run.state["needs_human_question"] == "Which API to keep?"
    assert [c[2] for c in client.comments] == ["carrier needs a human decision on this PR:\n\nWhich API to keep?"]
    labels = [x[2] for x in client.labelled]
    assert "carrier-needs-human" in str(labels) and "carrier-approved" not in str(labels)
    assert [x[2] for x in client.unlabelled] == ["carrier-fixing"]  # on_finish release_claim
    assert run.state["_on_finish"]["steps"]["explain"]["status"] == "skipped"


async def test_failure_releases_the_claim_and_posts_the_generic_comment():
    run, client = await _run({"status": "failed", "summary": "", "error": "agent crashed", "jobs": {}}, fail=True)
    assert run.status == "failed"
    assert [x[2] for x in client.unlabelled] == ["carrier-fixing"]
    assert len(client.comments) == 1 and client.comments[0][2].startswith("carrier stopped on this PR (failed)")
    assert "carrier-needs-human" not in str(client.labelled)
