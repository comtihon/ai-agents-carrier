"""The step a dynamic job attempt runs: what its agent must return."""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any

from app.domain.models.dynamic import Job, JobAttempt


def _job(*attempts: JobAttempt) -> Job:
    return Job(id="fix", title="fix", prompt="fix it", agent_id="ai-coder", category="execution", attempts=list(attempts))


async def test_a_job_step_requires_only_its_categorys_fields(monkeypatch):
    """`delegate`, `artifacts`, … are optional: an agent leaving them out is not failed for it."""
    import app.steps.agent_executor as ae
    from app.domain.models.dynamic import DynamicConfig
    from app.infrastructure.orchestration.dynamic import node

    seen: list[dict[str, Any]] = []

    async def fake_execute(agent_step: dict[str, Any], state: dict[str, Any], *a: Any, **kw: Any) -> dict[str, Any]:
        seen.append(agent_step)
        return {"summary": "done"}

    async def no_cleanup(*a: Any, **kw: Any) -> None:
        return None

    monkeypatch.setattr(ae, "execute_agent_step", fake_execute)
    monkeypatch.setattr("app.services.agent_cleanup.cleanup_run_agents", no_cleanup)
    monkeypatch.setattr(node, "_agents_for", lambda runner: None)
    runner = SimpleNamespace(id="wf", _current_run_repository=None, _callback_base_url="", _pvc_lease_repository=None,
                             _agent_task_repository=None, _warm_pod_repository=None, _use_meta_llm=False)
    config = DynamicConfig.model_validate({"agent_pool": [{"agent_id": "ai-coder", "categories": ["execution"]}]})
    run_job = node.make_job_runner(runner, {"id": "fix"}, config, "parent-1")  # type: ignore[arg-type]

    async def started(_child: str) -> None:
        return None

    out = await run_job(_job(JobAttempt(n=1)), JobAttempt(n=1), {"task": "fix it"}, started)
    assert out.status == "finished"
    assert seen[0]["success_criteria"] == {"required": []}
    assert "delegate" in seen[0]["output_mapping"]
