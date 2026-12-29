"""on_finish through the management MCP: set, kept, replaced, removed, refused.

A workflow that hands work to a person must still say so when a step before
the hand-off fails (the fail guard stops the graph there), which is what
on_finish is for. The MCP tools had no way to set it, and Slack, the usual
place to say so, was not an allowed on_finish type.
"""
from __future__ import annotations

import json
from unittest.mock import MagicMock

from app.application import management_tools as core
from app.infrastructure.orchestration.on_finish import ON_FINISH_STEP_TYPES
from tests.test_brain_write_prefixes import _MemWorkflowBackend

STEPS = json.dumps([{"id": "fix", "type": "llm", "user_template": "{request}"}])
LABEL = {"id": "label_failed", "type": "github", "operation": "add_labels", "labels": ["needs_human"],
         "when": "run_status == 'failed'"}
ALERT = {"id": "alert", "type": "slack", "action": "post", "channel": "C0", "text": "{run_error}",
         "when": "run_status == 'failed'"}


def _deps():
    deps = MagicMock()
    deps.workflow_backend = _MemWorkflowBackend()
    deps.refresh_runner = None
    deps.script_backend = None
    deps.data_source_backend = None
    return deps


async def test_create_update_and_read_on_finish():
    deps = _deps()
    out = await core.create_workflow(deps, "wf", "WF", "", STEPS, on_finish_json=json.dumps([LABEL]))
    assert "created" in out, out
    assert deps.workflow_backend.items["wf"].on_finish == [LABEL]
    assert '"label_failed"' in await core.get_workflow(deps, "wf")

    # Omitted keeps, a list replaces, [] removes.
    await core.update_workflow(deps, "wf", name="WF2")
    assert deps.workflow_backend.items["wf"].on_finish == [LABEL]
    await core.update_workflow(deps, "wf", on_finish_json=json.dumps([LABEL, ALERT]))
    assert [s["id"] for s in deps.workflow_backend.items["wf"].on_finish] == ["label_failed", "alert"]
    await core.update_workflow(deps, "wf", on_finish_json="[]")
    assert deps.workflow_backend.items["wf"].on_finish == []


async def test_slack_is_an_on_finish_type():
    assert "slack" in ON_FINISH_STEP_TYPES


async def test_invalid_on_finish_is_refused_and_nothing_is_stored():
    deps = _deps()
    await core.create_workflow(deps, "wf", "WF", "", STEPS)
    clash = await core.update_workflow(deps, "wf", on_finish_json=json.dumps([{**LABEL, "id": "fix"}]))
    assert "Invalid on_finish" in clash and "used twice" in clash
    waits = await core.update_workflow(deps, "wf", on_finish_json=json.dumps([{"id": "ok", "type": "human_approval"}]))
    assert "Invalid on_finish" in waits
    broken = await core.update_workflow(deps, "wf", on_finish_json="[{")
    assert "Invalid on_finish_json" in broken
    assert deps.workflow_backend.items["wf"].on_finish == []
