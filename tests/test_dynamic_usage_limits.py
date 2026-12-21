"""Dynamic steps and runtime usage limits: waiting without burning retries, fail_on_quota, parking."""

from __future__ import annotations

import asyncio
from datetime import datetime, timedelta, timezone

import pytest

from app.application.quota_queue import QuotaExceededError, QuotaQueue
from app.domain.models.dynamic import DynamicRunState, Job, JobAttempt
from app.domain.models.graph_run import GraphRun
from app.infrastructure.orchestration import usage_limits as ul
from app.infrastructure.orchestration.dynamic.engine import JobOutcome
from app.infrastructure.orchestration.dynamic.meta_agent import LlmMetaAgent
from app.infrastructure.orchestration.dynamic.node import _quota_llm_call, _RunStore
from app.infrastructure.orchestration.dynamic.quota import DynamicQuota
from app.infrastructure.persistence.quota_lock_backend import InMemoryQuotaLockStore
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


async def test_unknown_reset_is_tried_again_after_the_retry_interval(clock):
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    err = JobOutcome(status="failed", error="429 Too Many Requests: rate limit exceeded")
    runner = TimedRunner(clock, {"code-a": [err, err]})
    h = Harness(_cfg(), meta, runner, limit_policy=ul.UsageLimitPolicy(retry_s=600))
    assert await h.advance() == "completed"
    starts = [runner.started_at[("code-a", n)] for n in (1, 2, 3)]
    assert starts[1] - starts[0] == timedelta(seconds=600)
    assert starts[2] - starts[1] == timedelta(seconds=600)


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
    assert "ask_human" not in llm.prompts[0]  # R3: ask_human must not appear in bypass prompt
    assert "Nobody answers in bypass mode" in llm.prompts[2]

    # Still asking after that turn: bypass mode escalates to needs_human
    # (the meta-agent could not produce a valid decision; surface as needs_human
    # so the workflow can post a comment and add a label instead of failing).
    h = Harness(_cfg(automation="bypass"), LlmMetaAgent(ScriptedLLM(ask, ask, ask)), FakeRunner())
    assert await h.advance() == "needs_human"  # R5: distinct status, not "completed"
    assert h.state.needs_human is True
    assert h.state.needs_human_question is not None


# ─── with the runtime quota queue ───────────────────────────────────────────


def _quota(fail_on_quota: bool, run_id: str = "12345678-run") -> DynamicQuota:
    return DynamicQuota(QuotaQueue(InMemoryQuotaLockStore()), run_id, "orchestrator", fail_on_quota)


async def test_fail_on_quota_fails_the_dynamic_step_and_locks_the_runtime(clock):
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    runner = TimedRunner(clock, {"code-a": [limited()]})
    quota = _quota(True)
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY, quota=quota)
    assert await h.advance() == "failed"
    assert "fail_on_quota" in h.state.error and "agent:coder" in h.state.error
    lock = await quota.queue.store.get("agent:coder")
    assert lock is not None and lock.resets_at == RESET and lock.queue == []
    assert clock.slept == 0


async def test_fail_on_quota_fails_before_launching_on_a_locked_runtime(clock):
    quota = _quota(True)
    await quota.queue.store.lock("agent:coder", locked_until=NOW + timedelta(hours=1), kind="usage_limit",
                                 message="spent", resets_at=None)
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    runner = TimedRunner(clock)
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY, quota=quota)
    assert await h.advance() == "failed"
    assert "is out of quota" in h.state.error and runner.started_at == {}


async def test_waiting_jobs_park_the_run_and_it_resumes_from_the_mirrored_dag(clock):
    meta = ScriptedMeta(
        add(_job("code-a", "execution", "coder"), _job("test-b", "validation", "tester")),
        finish(),
    )
    runner = TimedRunner(clock, {"code-a": [limited()]}, delay=0.01)
    quota = _quota(False)
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY, quota=quota)
    with pytest.raises(ul.QuotaParked) as parked:
        await h.advance()
    assert parked.value.key == "agent:coder"
    # The other agent's job ran; nothing waited in this process.
    assert runner.started_at[("test-b", 1)] == NOW and clock.slept == 0
    lock = await quota.queue.store.get("agent:coder")
    assert [e.run_id for e in lock.queue] == ["12345678-run"] and lock.locked_until == RESET + timedelta(seconds=120)
    mirrored = DynamicRunState.model_validate(h.persisted[-1])
    assert mirrored.job("code-a").pending_reason == "usage_limit"

    # The queue resumes the run once the lock is due: it is the active run.
    clock.t = RESET + timedelta(seconds=120)
    assert (await quota.queue.store.claim_next("agent:coder", clock.t)).run_id == "12345678-run"
    resumed = Harness(_cfg(), ScriptedMeta(finish()), runner, state=mirrored, limit_policy=POLICY, quota=quota)
    assert await resumed.advance() == "completed"
    assert resumed.job("code-a").attempts[-1].reason == "resume"
    assert ul.RESUME_NOTE in runner.payload("code-a", 2)["feedback"]
    # Its job got past the limit: the runtime is free again.
    assert await quota.queue.store.get("agent:coder") is None


async def test_a_job_on_a_runtime_with_runs_queued_waits_behind_them(clock):
    quota = _quota(False, run_id="later-run")
    await quota.queue.store.lock("agent:coder", locked_until=NOW + timedelta(hours=1), kind="usage_limit",
                                 message="spent", resets_at=None, run_id="first-run", step_id="s")
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    runner = TimedRunner(clock)
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY, quota=quota)
    with pytest.raises(ul.QuotaParked):
        await h.advance()
    assert runner.started_at == {}
    lock = await quota.queue.store.get("agent:coder")
    assert [e.run_id for e in lock.queue] == ["first-run", "later-run"]


async def test_the_meta_llm_call_goes_through_its_accounts_queue(clock):
    credits = RuntimeError("Your credit balance is too low to access the Anthropic API.")
    answers: list = [credits, ("ok", None)]

    async def llm(system: str, user: str):
        out = answers.pop(0)
        if isinstance(out, Exception):
            raise out
        return out

    quota = _quota(False)
    call = _quota_llm_call(llm, quota, "llm:anthropic")
    with pytest.raises(ul.QuotaParked):
        await call("s", "u")
    lock = await quota.queue.store.get("llm:anthropic")
    assert lock.kind == "credits_exhausted" and lock.locked_until == NOW + timedelta(hours=1)
    assert [e.run_id for e in lock.queue] == ["12345678-run"]
    # Not due: a second ask parks again without calling the LLM.
    with pytest.raises(ul.QuotaParked):
        await call("s", "u")
    assert len(answers) == 1
    # Credits added: the lock is lifted, the queue lets the run through, the answer comes.
    await quota.queue.store.unlock("llm:anthropic", clock.t)
    await quota.queue.store.claim_next("llm:anthropic", clock.t)
    assert await call("s", "u") == ("ok", None)
    assert await quota.queue.store.get("llm:anthropic") is None

    failing = _quota(True)
    call = _quota_llm_call(llm_fail := _always(credits), failing, "llm:anthropic")
    with pytest.raises(QuotaExceededError):
        await call("s", "u")
    assert llm_fail.calls == 1


class _always:
    def __init__(self, exc: Exception) -> None:
        self.exc = exc
        self.calls = 0

    async def __call__(self, system: str, user: str):
        self.calls += 1
        raise self.exc


async def test_a_job_failing_for_another_reason_does_not_confirm_the_quota(clock):
    quota = _quota(False)
    store = quota.queue.store
    await store.lock("agent:coder", locked_until=NOW, kind="credits_exhausted", message="m", resets_at=None,
                     run_id="12345678-run", step_id="orchestrator")
    await store.enqueue("agent:coder", "other-run", "s", NOW)  # someone waits behind the probe
    assert (await store.claim_next("agent:coder", NOW)).run_id == "12345678-run"  # this run is the probe
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish())
    crash = JobOutcome(status="failed", error="the agent crashed")
    runner = TimedRunner(clock, {"code-a": [crash, crash, crash, crash]})
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY, quota=quota)
    # The crash says nothing about the credits: the run gives up the probe and
    # waits behind the next one instead of releasing everyone.
    with pytest.raises(ul.QuotaParked):
        await h.advance()
    lock = await store.get("agent:coder")
    assert lock is not None and not lock.confirmed and not lock.releases_all(clock.t)
    assert {e.run_id for e in lock.queue} == {"12345678-run", "other-run"}


async def test_a_job_asking_questions_releases_its_runtime(clock):
    quota = _quota(False)
    store = quota.queue.store
    await store.lock("agent:coder", locked_until=NOW, kind="credits_exhausted", message="m", resets_at=None,
                     run_id="12345678-run", step_id="orchestrator")
    await store.enqueue("agent:coder", "other-run", "s", NOW + timedelta(seconds=1))
    assert (await store.claim_next("agent:coder", NOW)).run_id == "12345678-run"
    meta = ScriptedMeta(add(_job("code-a", "execution", "coder")), finish(), finish())
    runner = TimedRunner(clock, {"code-a": [JobOutcome(status="needs_input", questions=["which branch?"])]})
    h = Harness(_cfg(), meta, runner, limit_policy=POLICY, quota=quota)
    await h.advance()
    lock = await store.get("agent:coder")
    # The job's agent answered (with a question): the quota is back, the others may go.
    assert lock is not None and lock.active is None and lock.confirmed


# ─── pool runtimes: a member in quota outweighs the pool's lock ─────────────


async def _pool_locked_quota(fail_on_quota: bool, has_member: bool) -> DynamicQuota:
    async def capacity(key: str) -> bool:
        assert key == "pool:eng"
        return has_member

    queue = QuotaQueue(InMemoryQuotaLockStore(), capacity=capacity)
    await queue.store.lock("pool:eng", locked_until=NOW + timedelta(days=1), kind="usage_limit",
                           message="weekly limit", resets_at=None)
    return DynamicQuota(queue, "12345678-run", "orchestrator", fail_on_quota)


@pytest.mark.parametrize("fail_on_quota", [True, False])
async def test_a_locked_pool_with_a_member_in_quota_does_not_block_jobs(clock, fail_on_quota):
    """Prod: one pool member's weekly limit locked ``pool:engineering``; every
    later run failed before launching a job though three members had quota."""
    quota = await _pool_locked_quota(fail_on_quota, has_member=True)
    assert await quota.blocked(["pool:eng"]) == {}
    await quota.queue.admit(run_id="r", key="pool:eng", step_id="code", fail_on_quota=fail_on_quota)


async def test_a_locked_pool_without_a_member_in_quota_still_blocks(clock):
    quota = await _pool_locked_quota(True, has_member=False)
    assert "pool:eng" in await quota.blocked(["pool:eng"])
    with pytest.raises(QuotaExceededError):
        await quota.queue.admit(run_id="r", key="pool:eng", step_id="code", fail_on_quota=True)


async def test_capacity_is_asked_only_for_pool_runtimes(clock):
    asked: list[str] = []

    async def capacity(key: str) -> bool:
        asked.append(key)
        return True

    queue = QuotaQueue(InMemoryQuotaLockStore(), capacity=capacity)
    await queue.store.lock("agent:coder", locked_until=NOW + timedelta(hours=1), kind="usage_limit",
                           message="spent", resets_at=None)
    quota = DynamicQuota(queue, "12345678-run", "orchestrator", True)
    assert "agent:coder" in await quota.blocked(["agent:coder"])
    assert asked == []
