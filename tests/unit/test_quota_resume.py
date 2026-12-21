"""Where the next attempt of a step that stopped on a usage limit finds its checkpoint."""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any

from app.domain.models.dynamic import Job, JobAttempt
from app.infrastructure.orchestration.dynamic.node import _previous_quota_checkpoint
from app.steps.acp_executor import quota_checkpoint_key
from app.steps.agent_executor import _quota_resume_checkpoint

CP = {"agent_id": "ai-coder", "session_id": "s1", "cwd": "/w/child-1", "workspace_run_id": "child-1",
      "task_key": "child-1_fix_0"}


class Runs:
    def __init__(self, states: dict[str, dict[str, Any]]) -> None:
        self.states = states

    async def get(self, run_id: str) -> Any:
        state = self.states.get(run_id)
        return None if state is None else SimpleNamespace(id=run_id, state=state)


class Tasks:
    def __init__(self, status: str) -> None:
        self.status = status

    async def get_task(self, key: str) -> dict[str, Any]:
        return {"_id": key, "status": self.status}


def _job(*attempts: JobAttempt) -> Job:
    return Job(id="fix", title="fix", prompt="fix it", agent_id="ai-coder", category="execution", attempts=list(attempts))


async def test_a_job_attempt_after_a_usage_limit_gets_the_previous_attempts_checkpoint():
    runs = Runs({"child-1": {quota_checkpoint_key("fix"): CP}})
    limited = JobAttempt(n=1, child_run_id="child-1", status="failed", usage_limit={"kind": "usage_limit"})
    current = JobAttempt(n=2)
    assert await _previous_quota_checkpoint(runs, _job(limited, current), current) == CP


async def test_a_job_attempt_after_another_failure_starts_afresh():
    runs = Runs({"child-1": {quota_checkpoint_key("fix"): CP}})
    failed = JobAttempt(n=1, child_run_id="child-1", status="failed", error="tests failed")
    current = JobAttempt(n=2)
    assert await _previous_quota_checkpoint(runs, _job(failed, current), current) is None


async def test_only_the_attempt_just_before_counts():
    runs = Runs({"child-1": {quota_checkpoint_key("fix"): CP}, "child-2": {}})
    limited = JobAttempt(n=1, child_run_id="child-1", status="failed", usage_limit={"kind": "usage_limit"})
    finished = JobAttempt(n=2, child_run_id="child-2", status="finished")
    current = JobAttempt(n=3)
    assert await _previous_quota_checkpoint(runs, _job(limited, finished, current), current) is None


async def test_a_first_attempt_has_no_checkpoint():
    current = JobAttempt(n=1)
    assert await _previous_quota_checkpoint(Runs({}), _job(current), current) is None


async def test_an_attempt_lost_to_a_restart_does_not_break_the_chain():
    runs = Runs({"child-1": {quota_checkpoint_key("fix"): CP}, "child-2": {}})
    limited = JobAttempt(n=1, child_run_id="child-1", status="failed", usage_limit={"kind": "usage_limit"})
    lost = JobAttempt(n=2, child_run_id="child-2", status="cancelled", reason="retry")
    current = JobAttempt(n=3, reason="restart")
    assert await _previous_quota_checkpoint(runs, _job(limited, lost, current), current) == CP


async def test_a_deliberately_stopped_attempt_ends_the_chain():
    runs = Runs({"child-1": {quota_checkpoint_key("fix"): CP}, "child-2": {}})
    limited = JobAttempt(n=1, child_run_id="child-1", status="failed", usage_limit={"kind": "usage_limit"})
    stopped = JobAttempt(n=2, child_run_id="child-2", status="cancelled", reason="retry")
    current = JobAttempt(n=3, reason="rewind")
    assert await _previous_quota_checkpoint(runs, _job(limited, stopped, current), current) is None


async def test_a_passed_checkpoint_wins():
    state = {"_resume_checkpoint": CP}
    assert await _quota_resume_checkpoint(state, Runs({}), "child-2", "fix", "child-2_fix_0") == CP


async def test_a_parked_workflow_step_finds_its_own_checkpoint_in_the_run():
    own = {**CP, "task_key": "run-1_fix_0"}
    runs = Runs({"run-1": {quota_checkpoint_key("fix"): own}})
    assert await _quota_resume_checkpoint({}, runs, "run-1", "fix", "run-1_fix_0") == own
    assert await _quota_resume_checkpoint({}, runs, "run-1", "fix", "run-1_fix_0", Tasks("limited")) == own


async def test_a_finished_steps_lingering_checkpoint_is_not_resumed():
    own = {**CP, "task_key": "run-1_fix_0"}
    runs = Runs({"run-1": {quota_checkpoint_key("fix"): own}})
    assert await _quota_resume_checkpoint({}, runs, "run-1", "fix", "run-1_fix_0", Tasks("finished")) is None


async def test_park_run_keeps_the_checkpoint_the_step_wrote_to_the_store():
    from app.infrastructure.orchestration.usage_limits import QuotaParked
    from app.infrastructure.orchestration.yaml_graph import park_run

    stored = {"_quota_checkpoint_fix": CP, "_agent_progress_fix": ["working"]}
    run = SimpleNamespace(id="run-1", state={"request": "x"}, status="running", current_step=None,
                          step_statuses={}, touch=lambda: None)
    written: list[dict[str, Any]] = []

    class Store(Runs):
        async def update(self, r: Any) -> None:
            written.append(dict(r.state))

    runner = SimpleNamespace(step_by_id=lambda _sid: None)
    parked = QuotaParked("runner:r:codex", "fix", "usage limit")
    await park_run(runner, run, Store({"run-1": stored}), parked)  # type: ignore[arg-type]
    assert written[-1]["_quota_checkpoint_fix"] == CP and written[-1]["request"] == "x"


async def test_a_later_visit_of_the_step_does_not_take_an_old_checkpoint():
    own = {**CP, "task_key": "run-1_fix_0"}
    runs = Runs({"run-1": {quota_checkpoint_key("fix"): own}})
    assert await _quota_resume_checkpoint({}, runs, "run-1", "fix", "run-1_fix_1") is None
    assert await _quota_resume_checkpoint({}, None, "run-1", "fix", "run-1_fix_0") is None
