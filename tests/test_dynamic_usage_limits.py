"""Dynamic steps waiting out a runtime's usage limit instead of burning retries."""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone

import pytest

from app.domain.models.dynamic import DynamicRunState, Job, JobAttempt
from app.domain.models.graph_run import GraphRun
from app.infrastructure.orchestration import usage_limits as ul
from app.infrastructure.orchestration.dynamic.engine import JobOutcome
from app.infrastructure.orchestration.dynamic.meta_agent import LlmMetaAgent
from app.infrastructure.orchestration.dynamic.node import _RunStore
from tests.test_dynamic_engine import FakeRunner, Harness, ScriptedLLM, ScriptedMeta, _cfg, _job, add, finish

NOW = datetime(2026, 12, 20, 16, 0, tzinfo=timezone.utc)
LIMIT = (
    "You\u2019ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit "
    "https://chatgpt.com/settings/usage to purchase more credits or try again at 4:42 PM."
)
RESET = datetime(2026, 12, 20, 16, 42, tzinfo=timezone.utc)
POLICY = ul.UsageLimitPolicy()


class FakeClock(ul.Clock):
    def __init__(self, now: datetime) -> None:
        self.t = now
        self.slept = 0.0

    def now(self) -> datetime:
        return self.t

    async def sleep(self, seconds: float) -> None:
        self.slept += seconds
        self.t += timedelta(seconds=seconds)
        await asyncio.sleep(0)


@pytest.fixture
def clock():
    fake = FakeClock(NOW)
    ul.set_clock(fake)
    yield fake
    ul.set_clock(None)


class TimedRunner(FakeRunner):
    """FakeRunner that notes the (fake) time each attempt starts."""

    def __init__(self, clock: FakeClock, *a, **kw) -> None:
        super().__init__(*a, **kw)
        self.clock = clock
        self.started_at: dict[tuple[str, int], datetime] = {}

    async def __call__(self, job: Job, attempt: JobAttempt, payload: dict, started) -> JobOutcome:
        self.started_at[(job.id, attempt.n)] = self.clock.now()
        return await super().__call__(job, attempt, payload, started)


def limited() -> JobOutcome:
    return JobOutcome(status="failed", error=LIMIT)


async def test_a_usage_limit_pauses_the_job_without_an_attempt_or_the_meta_agent(clock):
    meta = ScriptedMeta(
        add(_job("code-a", "execution", "coder"), _job("test-b", "validation", "tester")),
        finish(),
    )
    # More limit hits than retries: none of them may count.
    again = JobOutcome(status="failed", error="You've hit your limit. Try again in 10 minutes.")
    runner = TimedRunner(clock, {"code-a": [limited(), again, again]}, delay=0.01)
    h = Harness(_cfg(automation="bypass"), meta, runner, limit_policy=POLICY)
    assert await h.advance() == "completed"

    # The meta-agent only planned and finished: no failure situation.
    assert meta.kinds() == [["start"], ["phase_done"]]
    attempts = h.job("code-a").attempts
    assert [a.reason for a in attempts] == ["initial", "resume", "resume", "resume"]
    assert [a.status for a in attempts] == ["failed", "failed", "failed", "finished"]
    assert attempts[0].usage_limit["resets_at"] == RESET.isoformat()
    # The other agent's job ran at once, the limited one only after the reset.
    assert runner.started_at[("test-b", 1)] == NOW
    assert runner.started_at[("code-a", 2)] >= RESET + timedelta(seconds=120)
    # The resumed attempt is told why it runs again.
    assert ul.RESUME_NOTE in runner.payload("code-a", 2)["feedback"]
    assert any(e.kind == "usage_limit" and e.job_id == "code-a" for e in h.state.events)
    assert not any(e.kind == "attempt_failed" for e in h.state.events)
    assert h.job("code-a").resume_at is None and h.job("code-a").limit_since is None


async def test_jobs_on_a_limited_agent_wait_while_other_agents_continue(clock):
    meta = ScriptedMeta(
        add(
            _job("code-a", "execution", "coder"),
            _job("test-b", "validation", "tester"),
            _job("code-c", "execution", "coder", ["test-b"]),
        ),
        finish(),
    )
    runner = TimedRunner(clock, {"code-a": [limited()]}, delay=0.01)
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY)
    assert await h.advance() == "completed"
    resume = RESET + timedelta(seconds=120)
    assert runner.started_at[("test-b", 1)] == NOW
    # code-c was ready once test-b finished, but its agent (coder) was out of quota.
    assert runner.started_at[("code-c", 1)] >= resume
    assert h.job("code-c").attempts[0].reason == "initial"
    assert h.state.limited == {}


async def test_a_limit_past_the_max_wait_is_an_ordinary_failure(clock):
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    runner = TimedRunner(clock, {"code-a": [limited()]})
    h = Harness(_cfg(), meta, runner, limit_policy=ul.UsageLimitPolicy(max_wait_s=600))
    assert await h.advance() == "completed"
    first = h.job("code-a").attempts[0]
    assert "USAGE_LIMIT_MAX_WAIT_SECONDS" in (first.error or "")
    assert first.usage_limit is None
    assert h.job("code-a").attempts[1].reason == "retry"
    assert clock.slept == 0


async def test_unknown_reset_backs_off_and_doubles(clock):
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    err = JobOutcome(status="failed", error="429 Too Many Requests: rate limit exceeded")
    runner = TimedRunner(clock, {"code-a": [err, err]})
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY)
    assert await h.advance() == "completed"
    starts = [runner.started_at[("code-a", n)] for n in (1, 2, 3)]
    assert starts[1] - starts[0] == timedelta(seconds=900)
    assert starts[2] - starts[1] == timedelta(seconds=1800)
    assert h.job("code-a").limit_waits == 0  # reset once an attempt got past the limit


async def test_a_restarted_run_waits_only_for_what_is_left(clock):
    """The resume time lives in the DAG: a run resumed after a restart picks it up."""
    resume = NOW + timedelta(minutes=30)
    state = DynamicRunState(step_id="orchestrator", status="running", jobs=[
        Job(
            id="code-a", category="execution", agent_id="coder", prompt="do code-a",
            status="pending", pending_reason="usage_limit", resume_at=resume, limit_since=NOW - timedelta(hours=1),
            attempts=[JobAttempt(n=1, status="failed", error=LIMIT, finished_at=NOW, usage_limit={"kind": "usage_limit"})],
        ),
    ], limited={"agent:coder": resume})
    meta = ScriptedMeta(finish())
    runner = TimedRunner(clock, delay=0.0)
    h = Harness(_cfg(), meta, runner, state=state, limit_policy=POLICY)
    assert await h.advance() == "completed"
    assert runner.started_at[("code-a", 2)] == resume
    assert h.job("code-a").attempts[1].reason == "resume"
    assert meta.kinds() == [["phase_done"]]


async def test_run_store_mirrors_the_pause_onto_the_run():
    class Repo:
        def __init__(self) -> None:
            self.pauses: list[dict | None] = []

        async def set_dynamic(self, run_id, step_id, data, epoch=None) -> None:
            pass

        async def set_pause(self, run_id, pause, epoch=None) -> None:
            self.pauses.append(pause)

    run = GraphRun(id="r1", graph_id="wf", status="running")
    repo = Repo()
    store = _RunStore(run, repo, "orchestrator")
    resume = NOW + timedelta(minutes=10)
    state = DynamicRunState(step_id="orchestrator", jobs=[
        Job(id="a", category="execution", agent_id="coder", prompt="p", status="pending",
            pending_reason="usage_limit", resume_at=resume, limit_since=NOW,
            attempts=[JobAttempt(n=1, status="failed", usage_limit={"message": "limit", "resets_at": None})]),
    ])
    await store.save(state)
    assert run.pause is not None and run.pause.resume_at == resume and run.pause.job_ids == ["a"]
    assert repo.pauses[-1]["resume_at"] == resume
    await store.save(state)
    assert len(repo.pauses) == 1  # unchanged: not written again
    state.jobs[0].status = "running"
    await store.save(state)
    assert run.pause is None and repo.pauses[-1] is None


async def test_meta_agent_asking_a_human_in_bypass_gets_one_more_turn():
    ask = {"summary": "s", "actions": [{"kind": "ask_human", "text": "which branch?"}]}
    plan = {"summary": "s", "actions": [add(_job("code", "execution", "coder"))]}
    llm = ScriptedLLM(ask, ask, plan, {"summary": "done", "actions": [finish()]})
    h = Harness(_cfg(automation="bypass"), LlmMetaAgent(llm), FakeRunner())
    assert await h.advance() == "completed"
    assert "Never use ask_human" in llm.prompts[0]
    assert "Nobody answers in bypass mode" in llm.prompts[2]

    # Still asking after that turn: the step fails as before.
    h = Harness(_cfg(automation="bypass"), LlmMetaAgent(ScriptedLLM(ask, ask, ask)), FakeRunner())
    assert await h.advance() == "failed"
    assert "nobody answers in bypass mode" in h.state.error
