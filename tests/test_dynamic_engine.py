"""The job graph: a meta-agent orchestrating jobs on LangGraph, driven by events.

Every test runs the real LangGraph job graph (``build_job_graph``) with a
MemorySaver, a ``JobHub`` running the attempts in the background, a scripted
meta-agent and a scripted job runner.
"""

from __future__ import annotations

import asyncio
from datetime import datetime, timezone
import json
from collections.abc import Callable
from typing import Any

import pytest
from langgraph.checkpoint.memory import MemorySaver
from langgraph.types import Command

from app.domain.models.dynamic import Decision, DynamicConfig, DynamicRunState, Job, JobAttempt, Situation
from app.infrastructure.orchestration.dynamic.dispatcher import ProposedJob, validate_jobs
from app.infrastructure.orchestration.dynamic.engine import AttemptResult, JobDag, JobOutcome, reset_for_retry
from app.infrastructure.orchestration.dynamic.graph import build_job_graph, initial_input
from app.infrastructure.orchestration.dynamic.hub import JobHub
from app.infrastructure.orchestration.dynamic.meta_agent import LlmMetaAgent, MetaAction, MetaDecision, MetaView


def _cfg(**over: Any) -> DynamicConfig:
    base = {
        "agent_pool": [
            {"agent_id": "planner", "categories": ["planning"]},
            {"agent_id": "researcher", "max_instances": 2, "categories": ["planning"]},
            {"agent_id": "coder", "max_instances": 3, "categories": ["execution", "integration"]},
            {"agent_id": "tester", "max_instances": 2, "categories": ["validation"]},
        ],
        "datasources": [{"source_id": "crm", "operations": ["get_account"], "description": "customer accounts"}],
        "automation": "auto",
    }
    base.update(over)
    return DynamicConfig.model_validate(base)


def _job(id: str, category: str, agent: str, deps: list[str] | None = None, **extra: Any) -> dict:
    return {"id": id, "category": category, "agent_id": agent, "title": id, "prompt": f"do {id}", "depends_on": deps or [], **extra}


def add(*jobs: dict) -> dict:
    return {"kind": "add_jobs", "jobs": list(jobs)}


def finish(text: str = "done") -> dict:
    return {"kind": "finish", "text": text}


Script = dict | list | Callable[[MetaView], Any]


class ScriptedMeta:
    """A meta-agent answering from a script; records what it was shown."""

    def __init__(self, *answers: Script) -> None:
        self.answers = list(answers)
        self.views: list[MetaView] = []
        self.usage: dict[str, int] = {}

    async def decide(self, view: MetaView, validate) -> MetaDecision:
        self.views.append(view.situations and MetaView(view.request, view.config, view.roster, view.dag.model_copy(deep=True), list(view.situations)))
        if not self.answers:
            raise AssertionError(f"meta-agent asked more than scripted: {[s.kind for s in view.situations]}")
        answer = self.answers.pop(0)
        data = answer(view) if callable(answer) else answer
        if not (isinstance(data, dict) and "actions" in data):
            data = {"summary": "scripted", "actions": data if isinstance(data, list) else [data]}
        decision = MetaDecision.model_validate(data)
        errors = validate(decision)
        assert not errors, errors
        self.usage = {"total_tokens": self.usage.get("total_tokens", 0) + 10}
        return decision

    def kinds(self) -> list[list[str]]:
        return [[s.kind for s in v.situations] for v in self.views]


class FakeRunner:
    """Scripted outcomes per job id (consumed per attempt); ``hold`` keeps a job running until released."""

    def __init__(self, script: dict[str, list[JobOutcome]] | None = None, delay: float = 0.0) -> None:
        self.script = script or {}
        self.delay = delay
        self.calls: list[tuple[str, int, dict]] = []
        self.cancelled: list[tuple[str, int]] = []
        self.holds: dict[str, asyncio.Event] = {}
        self.started: dict[str, asyncio.Event] = {}
        self.concurrent = 0
        self.max_concurrent = 0

    def hold(self, job_id: str) -> asyncio.Event:
        self.holds[job_id] = asyncio.Event()
        self.started[job_id] = asyncio.Event()
        return self.holds[job_id]

    async def __call__(self, job: Job, attempt: JobAttempt, payload: dict, started) -> JobOutcome:
        await started(f"child-{job.id}-{attempt.n}")
        self.calls.append((job.id, attempt.n, payload))
        self.concurrent += 1
        self.max_concurrent = max(self.max_concurrent, self.concurrent)
        try:
            if job.id in self.started:
                self.started[job.id].set()
            if job.id in self.holds:
                await self.holds[job.id].wait()
            await asyncio.sleep(self.delay)
        except asyncio.CancelledError:
            self.cancelled.append((job.id, attempt.n))
            raise
        finally:
            self.concurrent -= 1
        queue = self.script.get(job.id)
        if queue:
            return queue.pop(0)
        return JobOutcome(status="finished", output={"summary": f"{job.id} done"})

    def ran(self, job_id: str) -> int:
        return sum(1 for c in self.calls if c[0] == job_id)

    def payload(self, job_id: str, n: int) -> dict:
        return next(c[2] for c in self.calls if c[0] == job_id and c[1] == n)


def F(**output: Any) -> JobOutcome:
    return JobOutcome(status="finished", output=output)


class Harness:
    """One dynamic step's job graph on its own thread; ``advance`` runs it to the next pause."""

    def __init__(self, cfg: DynamicConfig, meta: Any, runner: FakeRunner, state: DynamicRunState | None = None, **kw: Any) -> None:
        self.persisted: list[dict] = []
        self.attempt_events: list[tuple[str, int, str | None, str | None]] = []
        self.delivered: list[tuple[str, str]] = []
        self.hub = JobHub()

        async def on_attempt(job_id: str, n: int, child: str | None, result: AttemptResult | None) -> None:
            self.attempt_events.append((job_id, n, child, result.status if result else None))

        async def deliver(child_run_id: str, text: str) -> None:
            self.delivered.append((child_run_id, text))

        self.hub.configure(job_runner=runner, on_attempt=on_attempt, recorded=kw.pop("recorded", None), deliver_answer=deliver)

        async def persist(s: DynamicRunState) -> None:
            self.persisted.append(s.model_dump(mode="json"))

        self.graph = build_job_graph(
            config=cfg, meta=meta, roster="(roster)", request="build features A and B", run_id="12345678-run",
            hub=self.hub, persist=persist, checkpointer=MemorySaver(), wake_seconds=0.05, **kw,
        )
        self.config = {"configurable": {"thread_id": "t"}, "recursion_limit": 10_000}
        self.initial = state or DynamicRunState(step_id="orchestrator")
        self.started = False
        self.state = self.initial
        self.approvals: list[dict] = []

    async def advance(self, resolution: dict[str, Any] | None = None) -> str:
        if not self.started:
            self.started = True
            out = await asyncio.wait_for(self.graph.ainvoke(initial_input(self.initial), self.config), 10)
        else:
            out = await asyncio.wait_for(self.graph.ainvoke(Command(resume=resolution), self.config), 10)
        self.state = DynamicRunState.model_validate(out["dag"])
        self.approvals = out.get("approvals") or []
        if out.get("__interrupt__"):
            return "gate"
        return self.state.status

    def job(self, job_id: str) -> Job:
        job = self.state.job(job_id)
        assert job is not None, job_id
        return job


# ─── config and validation ───────────────────────────────────────────────────


def test_config_defaults_and_rules():
    cfg = DynamicConfig.from_step({"id": "x", "type": "dynamic", "next": "END", "agent_pool": [{"agent_id": "a"}], "jobs": {"validation": {"min": 1, "max": 2}}})
    assert cfg.jobs["execution"].min == 0 and cfg.jobs["validation"].min == 1
    assert DynamicConfig.model_validate({"limits": {"max_handbacks": 4}}).limits.max_retries == 4  # old name still read
    with pytest.raises(ValueError):
        DynamicConfig.model_validate({"agent_pool": [{"agent_id": "a"}, {"agent_id": "a"}]})
    with pytest.raises(ValueError):
        DynamicConfig.model_validate({"plan": []})


def test_approval_policy_by_mode():
    assert _cfg(automation="ask").needs_approval("rearrange")
    assert _cfg(automation="plan").needs_approval("plan")
    assert not _cfg(automation="plan").needs_approval("rearrange")
    assert _cfg(automation="auto").needs_approval("question")
    assert not _cfg(automation="bypass").needs_approval("escalation")


def test_validate_jobs_catches_pool_category_cycle_datasource_and_slot_violations():
    cfg = _cfg(jobs={"execution": {"min": 1, "max": 2}})
    jobs = [
        ProposedJob(**_job("a", "execution", "coder", ["b"])),
        ProposedJob(**_job("b", "execution", "coder", ["a"])),
        ProposedJob(**_job("c", "execution", "coder", datasources=["billing"])),
        ProposedJob(**_job("d", "validation", "coder")),
        ProposedJob(**_job("e", "execution", "ghost")),
    ]
    errors = " | ".join(validate_jobs(jobs, cfg, []))
    assert "cycle" in errors
    assert "may only fill" in errors
    assert "not in the pool" in errors
    assert "data source 'billing' is not enabled" in errors
    assert "too many execution jobs" in errors


# ─── orchestration ───────────────────────────────────────────────────────────


async def test_understood_request_is_planned_in_full_and_finished_by_the_meta_agent():
    meta = ScriptedMeta(
        add(_job("code-a", "execution", "coder", owns=["a/**"]), _job("code-b", "execution", "coder", owns=["b/**"]),
            _job("test", "validation", "tester", ["code-a", "code-b"])),
        finish("A and B are built and tested"),
    )
    runner = FakeRunner(delay=0.01)
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert meta.kinds() == [["start"], ["phase_done"]]
    assert [c[0] for c in runner.calls][2] == "test" and runner.max_concurrent == 2
    assert set(runner.payload("test", 1)["upstream"]) == {"code-a", "code-b"}
    assert h.state.summary.startswith("A and B are built and tested")
    assert h.state.usage["total_tokens"] == 20


async def test_unclear_request_gathers_information_first_then_plans_the_next_phase():
    def plan_from_findings(view: MetaView) -> dict:
        assert view.dag.job("gather").output == {"summary": "gather done"}
        return add(
            _job("research", "planning", "researcher", ["gather"]),
            _job("code", "execution", "coder", ["research"], datasources=["crm"]),
            _job("review", "validation", "tester", ["code"]),
        )

    meta = ScriptedMeta(add(_job("gather", "planning", "researcher", datasources=["crm"])), plan_from_findings, finish())
    runner = FakeRunner()
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert meta.kinds() == [["start"], ["phase_done"], ["phase_done"]]
    assert [c[0] for c in runner.calls] == ["gather", "research", "code", "review"]
    assert runner.payload("code", 1)["datasources"] == [{"source_id": "crm", "operations": ["get_account"], "description": "customer accounts"}]


async def test_a_failed_part_is_retried_alone_without_the_meta_agent():
    meta = ScriptedMeta(add(*[_job(f"code-{p}", "execution", "coder", owns=[f"{p}/**"]) for p in "abc"]), finish())
    runner = FakeRunner({"code-b": [JobOutcome(status="failed", error="pod crashed")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert (runner.ran("code-a"), runner.ran("code-b"), runner.ran("code-c")) == (1, 2, 1)
    assert "pod crashed" in runner.payload("code-b", 2)["feedback"]
    assert meta.kinds() == [["start"], ["phase_done"]]


async def test_failures_beyond_the_retries_go_to_the_meta_agent():
    def give_up(view: MetaView) -> dict:
        assert view.situations[0].kind == "failure" and view.situations[0].detail["error"] == "boom"
        return {"kind": "fail", "text": "the coder cannot build it"}

    meta = ScriptedMeta(add(_job("code", "execution", "coder")), give_up)
    runner = FakeRunner({"code": [JobOutcome(status="failed", error="boom")] * 3})
    h = Harness(_cfg(limits={"max_retries": 2}), meta, runner)
    assert await h.advance() == "failed"
    assert runner.ran("code") == 3 and h.state.error == "the coder cannot build it"


async def test_a_failure_only_a_person_can_fix_ends_needs_human_without_retry_or_meta_agent():
    meta = ScriptedMeta(add(_job("code", "execution", "coder")))
    blocked = JobOutcome(status="failed", error="the agent needs a person: grant Workflows write", needs_human=True)
    runner = FakeRunner({"code": [blocked]})
    h = Harness(_cfg(limits={"max_retries": 2}), meta, runner)
    assert await h.advance() == "needs_human"
    assert runner.ran("code") == 1
    assert meta.kinds() == [["start"]]  # no failure situation for the meta-agent to work around
    assert "grant Workflows write" in (h.state.needs_human_question or "")
    assert h.job("code").attempts[0].needs_human is True



async def test_needs_human_without_step_error_uses_the_agents_delegate_request():
    # Real run: the coder ended needs_human and put its reason in `delegate`;
    # the PR comment and Slack said only "no reason given".
    meta = ScriptedMeta(add(_job("code", "execution", "coder")))
    blocked = JobOutcome(
        status="failed",
        error="the agent needs a person: no reason given",
        needs_human=True,
        output={"summary": "jsdom 31 needs Node 22", "delegate": "Bump node:20.19.0 to node:22 in cloudbuild-ci.yaml"},
    )
    h = Harness(_cfg(), meta, FakeRunner({"code": [blocked]}))
    assert await h.advance() == "needs_human"
    question = h.state.needs_human_question or ""
    assert "Bump node:20.19.0 to node:22 in cloudbuild-ci.yaml" in question
    assert "no reason given" not in question


async def test_needs_human_without_any_reason_falls_back_to_the_summary():
    meta = ScriptedMeta(add(_job("code", "execution", "coder")))
    blocked = JobOutcome(status="failed", error="the agent needs a person: no reason given", needs_human=True,
                         output={"summary": "CI pins Node 20", "delegate": "none"})
    h = Harness(_cfg(), meta, FakeRunner({"code": [blocked]}))
    assert await h.advance() == "needs_human"
    assert "CI pins Node 20" in (h.state.needs_human_question or "")

# ─── going back in the graph ─────────────────────────────────────────────────


async def test_verdict_fail_deterministically_rewinds_handback_target():
    """validator verdict:fail routes directly to handback_to without consulting the meta-agent.

    Previously the engine raised a change_request situation for the meta-agent to
    decide on.  Now the engine acts immediately: it rewinds the execution job(s)
    named in handback_to, resets the validator to pending, and lets the cycle
    run again.  The meta-agent is never called for the verdict-fail itself.
    """
    meta = ScriptedMeta(
        add(_job("research", "planning", "researcher"), _job("code", "execution", "coder", ["research"]),
            _job("review", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"review": [F(verdict="fail", feedback="wrong approach, use streaming", handback_to=["code"]), F(verdict="pass")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    # research runs once; code and review run twice (one cycle of review round)
    assert [c[0] for c in runner.calls] == ["research", "code", "review", "code", "review"]
    # the feedback from the validator is in the coder's note
    assert any("wrong approach, use streaming" in n for n in runner.payload("code", 2)["notes"])
    assert h.job("code").attempts[1].reason == "rewind"
    # meta-agent was not consulted for the verdict-fail
    assert meta.kinds() == [["start"], ["phase_done"]]
    assert h.state.rearrangements == 0  # no meta-agent rearrangements


async def test_coder_needs_info_after_deterministic_rewind_meta_adds_research():
    """validator verdict:fail → engine rewinds code → code asks for help → meta adds research job."""
    # The validator verdict:fail is handled deterministically (no meta-agent call).
    # The rewound coder then asks for help: meta-agent reacts to needs_help.
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        [
            add(_job("dig", "planning", "researcher")),
            {"kind": "update_job", "job_id": "code", "changes": {"depends_on": ["dig"]}},
            {"kind": "rewind", "job_ids": ["code"], "text": "Wait for dig's findings on X streaming, then redo."},
        ],
        finish(),
    )
    runner = FakeRunner({
        "review": [F(verdict="fail", feedback="wrong approach"), F(verdict="pass")],
        "code": [F(summary="v1"), F(summary="blocked", delegate="how does X stream?"), F(summary="v2")],
    })
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    # meta is called for: start, needs_help (after rewind), phase_done
    assert meta.kinds()[1] == ["needs_help"]
    assert [c[0] for c in runner.calls] == ["code", "review", "code", "dig", "code", "review"]
    third = runner.payload("code", 3)
    assert third["upstream"]["dig"]["output"] == {"summary": "dig done"}
    assert any("dig's findings" in n for n in third["notes"])


async def test_agent_question_is_answered_by_the_meta_agent():
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder")),
        {"kind": "answer", "job_id": "code", "text": "postgres, as the research said"},
        finish(),
    )
    runner = FakeRunner({"code": [JobOutcome(status="needs_input", questions=["which db?"])]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert runner.payload("code", 2)["clarification_context"] == {"which db?": "postgres, as the research said"}
    assert h.job("code").attempts[1].reason == "answer"


async def test_live_question_from_a_running_agent_is_answered_while_others_keep_working():
    runner = FakeRunner()
    release = runner.hold("code")

    def answer_live(view: MetaView) -> dict:
        s = view.situations[0]
        assert s.kind == "live_question" and s.detail["question"] == "tabs or spaces?"
        return {"kind": "answer", "job_id": "code", "text": "spaces"}

    meta = ScriptedMeta(add(_job("code", "execution", "coder"), _job("other", "execution", "coder")), answer_live, finish())
    h = Harness(_cfg(), meta, runner)
    task = asyncio.create_task(h.advance())
    await asyncio.wait_for(runner.started["code"].wait(), 5)
    assert h.hub.ask("child-code-1", "tabs or spaces?")
    for _ in range(200):
        if h.delivered:
            break
        await asyncio.sleep(0.01)
    assert h.delivered == [("child-code-1", "spaces")]
    release.set()
    assert await task == "completed"
    assert runner.ran("code") == 1  # answered live, not restarted
    assert any("spaces" in n.text for n in h.job("code").notes)


async def test_meta_agent_stops_a_running_agent_it_no_longer_needs():
    """meta-agent can remove a concurrent job during a failure situation (infra error, not verdict-fail)."""
    # Use a plain infrastructure error (not verdict-fail) so the meta-agent is consulted.
    # Verdict-fail is now handled deterministically by the engine (no meta-agent call).
    runner = FakeRunner()
    runner.hold("slow")  # never released: only stopping it ends it

    meta = ScriptedMeta(
        add(_job("code-a", "execution", "coder"), _job("slow", "execution", "coder"),
            _job("check-a", "validation", "tester", ["code-a"])),
        [
            {"kind": "remove", "job_ids": ["slow"], "text": "approach abandoned"},
            {"kind": "rewind", "job_ids": ["check-a", "code-a"], "text": "use the other approach"},
        ],
        finish(),
    )
    # check-a exhausts its retries (max_retries=0 → failure on first attempt)
    runner.script["check-a"] = [
        JobOutcome(status="failed", error="infra crash"),
        F(summary="ok"),
    ]
    runner.script["code-a"] = [F(summary="v1"), F(summary="v2")]
    h = Harness(_cfg(limits={"max_retries": 0}), meta, runner)
    assert await h.advance() == "completed"
    assert ("slow", 1) in runner.cancelled
    assert h.job("slow").status == "removed" and h.job("slow").attempts[0].status == "cancelled"
    assert runner.ran("code-a") == 2


async def test_message_with_restart_stops_the_agent_and_starts_it_over():
    runner = FakeRunner()
    runner.hold("code")

    def restart(view: MetaView) -> dict:
        assert view.situations[0].kind == "live_question"
        return {"kind": "message", "job_id": "code", "text": "requirements changed: add B too", "restart": True}

    meta = ScriptedMeta(add(_job("code", "execution", "coder")), restart, finish())
    h = Harness(_cfg(), meta, runner)
    task = asyncio.create_task(h.advance())
    await asyncio.wait_for(runner.started["code"].wait(), 5)
    runner.started["code"].clear()
    h.hub.ask("child-code-1", "anything else?")
    await asyncio.wait_for(runner.started["code"].wait(), 5)  # attempt 2 started
    runner.holds["code"].set()
    assert await task == "completed"
    assert ("code", 1) in runner.cancelled
    assert "add B too" in runner.payload("code", 2)["feedback"]
    assert h.job("code").attempts[1].reason == "restart"


# ─── humans ──────────────────────────────────────────────────────────────────


async def test_plan_mode_gates_the_plan_and_a_rejection_goes_back_to_the_meta_agent():
    def replan(view: MetaView) -> dict:
        assert [s.kind for s in view.situations] == ["start", "rejected"]
        assert view.situations[1].detail["reason"] == "split it"
        return add(_job("code-a", "execution", "coder"), _job("code-b", "execution", "coder"))

    meta = ScriptedMeta(add(_job("code", "execution", "coder")), replan, finish())
    runner = FakeRunner()
    h = Harness(_cfg(automation="plan"), meta, runner)
    assert await h.advance() == "gate"
    assert runner.calls == [] and h.state.status == "waiting_approval"
    assert await h.advance({"approved": False, "reason": "split it"}) == "gate"
    assert await h.advance({"approved": True, "approver_name": "ann"}) == "completed"  # finishing drops nothing: no gate
    assert sorted(c[0] for c in runner.calls) == ["code-a", "code-b"]
    assert h.approvals[0]["approved"] is False and h.approvals[1]["approver_name"] == "ann"


async def test_edited_plan_from_a_human_is_honoured():
    meta = ScriptedMeta(add(_job("code", "execution", "coder")), finish())
    runner = FakeRunner()
    h = Harness(_cfg(automation="plan"), meta, runner)
    assert await h.advance() == "gate"
    assert await h.advance({"approved": True, "corrections": {"jobs": [_job("mine", "execution", "coder")]}}) == "completed"
    assert [c[0] for c in runner.calls] == ["mine"] and h.job("mine").created_by == "human"


async def test_meta_agent_asks_a_human_and_the_answer_reaches_the_job():
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder")),
        {"kind": "ask_human", "job_id": "code", "text": "Which customer is this for?"},
        finish(),
    )
    runner = FakeRunner({"code": [JobOutcome(status="needs_input", questions=["which customer?"])]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "gate"
    assert h.state.open_decisions()[0].kind == "question"
    assert await h.advance({"approved": True, "corrections": {"answers": {"customer": "ACME"}}}) == "completed"
    assert runner.payload("code", 2)["clarification_context"] == {"customer": "ACME"}


async def test_ask_mode_gates_plans_and_rearrangements():
    # verdict:fail is handled deterministically now — no meta-agent rearrangement gate.
    # In ask mode, only the initial plan needs approval.
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"review": [F(verdict="fail", feedback="x"), F(verdict="pass")]})
    h = Harness(_cfg(automation="ask"), meta, runner)
    assert await h.advance() == "gate"                       # plan approval
    assert await h.advance({"approved": True}) == "completed"
    assert [c[0] for c in runner.calls] == ["code", "review", "code", "review"]


async def test_rearrangement_budget_exhaustion_escalates_and_bypass_fails():
    # Test rearrangement budget via a code job failure (infra error, not verdict-fail).
    # The meta-agent rewinds code twice; the second rewind hits the budget.
    plan = add(_job("code", "execution", "coder"))
    rewind = {"kind": "rewind", "job_ids": ["code"], "text": "again"}
    fail_code = JobOutcome(status="failed", error="infra error")

    h = Harness(
        _cfg(limits={"max_rearrangements": 1, "max_retries": 0}),
        ScriptedMeta(plan, rewind, rewind),
        FakeRunner({"code": [fail_code, fail_code]}),
    )
    assert await h.advance() == "gate"
    assert h.state.open_decisions()[0].kind == "escalation"

    h = Harness(
        _cfg(automation="bypass", limits={"max_rearrangements": 1, "max_retries": 0}),
        ScriptedMeta(plan, rewind, rewind),
        FakeRunner({"code": [fail_code, fail_code]}),
    )
    assert await h.advance() == "failed"
    assert "rearrangement budget" in h.state.error


# ─── authored DAGs ───────────────────────────────────────────────────────────


async def test_authored_plan_runs_without_the_meta_agent_until_something_needs_it():
    # verdict:fail is handled deterministically — the meta-agent is not consulted.
    # An authored DAG with a validator running against an execution job now
    # handles verdict:fail entirely within the engine.
    cfg = _cfg(automation="plan", plan=[_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])])
    meta = ScriptedMeta()  # meta-agent not consulted for verdict:fail
    runner = FakeRunner({"review": [F(verdict="fail", feedback="rename it"), F(verdict="pass")]})
    h = Harness(cfg, meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["code", "review", "code", "review"]
    assert {j.created_by for j in h.state.jobs} == {"author"}
    assert meta.kinds() == []  # engine handled the cycle; meta never called


async def test_invalid_authored_plan_fails_the_run():
    h = Harness(_cfg(plan=[_job("code", "execution", "tester")]), ScriptedMeta(), FakeRunner())
    assert await h.advance() == "failed"
    assert "authored plan is invalid" in h.state.error and "may only fill" in h.state.error


# ─── restarts, retries, stops ────────────────────────────────────────────────


async def test_attempts_without_a_live_task_are_adopted_or_rerun_after_a_restart():
    state = DynamicRunState(step_id="orchestrator", status="running", jobs=[
        Job(id="a", category="execution", agent_id="coder", prompt="p", status="running", attempts=[JobAttempt(n=1, child_run_id="c-a")]),
        Job(id="b", category="execution", agent_id="coder", prompt="p", status="running", attempts=[JobAttempt(n=1, child_run_id="c-b")]),
        Job(id="check", category="validation", agent_id="tester", prompt="p", depends_on=["a", "b"]),
    ])
    done = AttemptResult(status="finished", output={"summary": "a ok"}, job_id="a", attempt=1, child_run_id="c-a")
    runner = FakeRunner()
    h = Harness(_cfg(), ScriptedMeta(finish()), runner, state=state, recorded=lambda j, n: done if (j, n) == ("a", 1) else None)
    assert await h.advance() == "completed"
    assert [(c[0], c[1]) for c in runner.calls] == [("b", 2), ("check", 1)]
    assert h.job("a").output == {"summary": "a ok"} and len(h.job("a").attempts) == 1
    assert h.job("b").attempts[0].status == "cancelled" and h.job("b").attempts[1].reason == "restart"


async def test_a_result_recorded_before_a_restart_settles_its_running_job():
    """Prod incident: the attempt's result was mirrored onto the DAG (attempt
    finished, output stored) but the process died before the engine settled
    the job, so the restored DAG had a running job whose last attempt was
    already finished. The adopted result was dropped as "already settled", the
    job stayed running, and wait/schedule looped with no pause, writing ~3000
    checkpoints a minute until Mongo ran out of space."""
    done = AttemptResult(status="finished", output={"summary": "a ok"}, job_id="a", attempt=1, child_run_id="c-a")
    settled = JobAttempt(n=1, child_run_id="c-a", status="finished", output={"summary": "a ok"},
                         finished_at=datetime.now(timezone.utc))
    state = DynamicRunState(step_id="orchestrator", status="running", jobs=[
        Job(id="a", category="execution", agent_id="coder", prompt="p", status="running", attempts=[settled]),
        Job(id="check", category="validation", agent_id="tester", prompt="p", depends_on=["a"]),
    ])
    runner = FakeRunner()
    h = Harness(_cfg(), ScriptedMeta(finish()), runner, state=state, recorded=lambda j, n: done if (j, n) == ("a", 1) else None)
    assert await asyncio.wait_for(h.advance(), timeout=5) == "completed"
    assert [(c[0], c[1]) for c in runner.calls] == [("check", 1)]
    assert h.job("a").status == "finished" and len(h.job("a").attempts) == 1
    assert h.job("a").output == {"summary": "a ok"}


async def test_reset_for_retry_keeps_finished_jobs():
    from app.infrastructure.orchestration.dynamic.engine import reset_for_retry

    meta = ScriptedMeta(add(_job("a", "execution", "coder"), _job("b", "execution", "coder")), {"kind": "fail", "text": "b broke"})
    runner = FakeRunner({"b": [JobOutcome(status="failed", error="boom")]})
    h = Harness(_cfg(limits={"max_retries": 0}), meta, runner)
    assert await h.advance() == "failed"
    state = DynamicRunState.model_validate(reset_for_retry(h.persisted[-1]))
    assert state.job("a").status == "finished" and state.job("b").status == "pending"
    h2 = Harness(_cfg(limits={"max_retries": 0}), ScriptedMeta(finish()), runner, state=state)
    assert await h2.advance() == "completed"
    assert runner.ran("a") == 1


async def test_stop_check_cancels_running_attempts_and_fails():
    runner = FakeRunner()
    runner.hold("a")
    calls = {"n": 0}

    async def stop() -> bool:
        calls["n"] += 1
        return calls["n"] > 1

    h = Harness(_cfg(), ScriptedMeta(add(_job("a", "execution", "coder"), _job("b", "execution", "coder", ["a"]))), runner, stop_check=stop)
    assert await h.advance() == "failed"
    assert h.state.error == "run was stopped"
    await asyncio.sleep(0.05)
    assert runner.cancelled == [("a", 1)] and h.job("b").status == "cancelled"


async def test_job_input_carries_git_volume_conventions_and_attempt_reports():
    cfg = _cfg(repo={"url": "https://git/x.git", "verify": ["make test"]}, shared_volume={"mount_point": "/shared"})
    runner = FakeRunner()
    h = Harness(cfg, ScriptedMeta(add(_job("code", "execution", "coder", owns=["src/**"])), finish()), runner)
    assert await h.advance() == "completed"
    ws = runner.payload("code", 1)["workspace"]
    assert ws["job_branch"] == "carrier/12345678/code"
    assert ws["integration_branch"] == "carrier/12345678"
    assert ws["output_dir"] == "/shared/jobs/code/out"
    assert runner.payload("code", 1)["job"]["owns"] == ["src/**"]
    assert h.attempt_events == [("code", 1, "child-code-1", None), ("code", 1, "child-code-1", "finished")]


# ─── the meta-LLM ────────────────────────────────────────────────────────────


def _fence(obj: Any) -> str:
    return "```json\n" + json.dumps(obj) + "\n```"


class ScriptedLLM:
    def __init__(self, *answers: Any) -> None:
        self.answers = list(answers)
        self.prompts: list[str] = []

    async def __call__(self, system: str, user: str):
        self.prompts.append(user)
        ans = self.answers.pop(0)
        return (ans if isinstance(ans, str) else _fence(ans)), {"total_tokens": 15}


async def test_llm_meta_agent_sees_the_dag_and_repairs_an_invalid_answer_once():
    bad = {"summary": "s", "actions": [add(_job("code", "execution", "coder", datasources=["billing"]))]}
    good = {"summary": "s", "actions": [add(_job("code", "execution", "coder", datasources=["crm"]))]}
    llm = ScriptedLLM(bad, good, {"summary": "done", "actions": [finish()]})
    h = Harness(_cfg(), LlmMetaAgent(llm), FakeRunner())
    assert await h.advance() == "completed"
    assert "Data sources you may grant:\n- crm: operations get_account" in llm.prompts[0]
    assert "data source 'billing' is not enabled" in llm.prompts[1]
    assert "- code [execution] agent=coder status=finished" in llm.prompts[2]
    assert h.state.usage["total_tokens"] == 45

    h = Harness(_cfg(), LlmMetaAgent(ScriptedLLM(bad, bad)), FakeRunner())
    assert await h.advance() == "failed"
    assert "still invalid" in h.state.error


async def test_a_decision_that_leaves_a_waiting_job_unsettled_is_rejected():
    llm = ScriptedLLM(
        {"actions": [add(_job("code", "execution", "coder"))]},
        {"actions": [add(_job("extra", "planning", "researcher"))]},  # ignores the question
        {"actions": [{"kind": "answer", "job_id": "code", "text": "yes"}]},
        {"actions": [finish()]},
    )
    runner = FakeRunner({"code": [JobOutcome(status="needs_input", questions=["ok?"])]})
    h = Harness(_cfg(), LlmMetaAgent(llm), runner)
    assert await h.advance() == "completed"
    assert "job 'code' waits on its question" in llm.prompts[2]


async def test_jobs_planned_in_the_last_round_of_a_schedule_still_start():
    """After a verdict:fail cycle completes, meta-agent plans the next phase."""
    # verdict:fail rewinds code deterministically; after the second review passes,
    # meta-agent gets phase_done and adds polish.
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        add(_job("polish", "execution", "coder", ["review"])),
        finish(),
    )
    runner = FakeRunner({"review": [F(verdict="fail", feedback="style nit"), F(verdict="pass")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["code", "review", "code", "review", "polish"]
    assert meta.kinds() == [["start"], ["phase_done"], ["phase_done"]]


def test_a_malformed_update_is_rejected_by_validation():
    from app.infrastructure.orchestration.dynamic.engine import JobDag
    from app.infrastructure.orchestration.dynamic.meta_agent import MetaAction

    state = DynamicRunState(step_id="s", jobs=[Job(id="code", category="execution", agent_id="coder", prompt="p", status="finished")])
    dag = JobDag(config=_cfg(), state=state, meta=ScriptedMeta(), roster="", request="", run_id="r")
    errors = dag.validate(MetaDecision(actions=[MetaAction(kind="update_job", job_id="code", changes={"depends_on": 5})]), [])
    assert errors and "depends_on" in errors[0]


# ─── messages to running agents ──────────────────────────────────────────────

# While "code" runs, "check" fails on "other": the meta-agent reacts by messaging "code".
# code and other run in parallel; check validates other.
# A failure on other (infra error) triggers the meta-agent while code is still running.
_PARTS = add(_job("code", "execution", "coder"), _job("other", "execution", "coder"), _job("check", "validation", "tester", ["other"]))


async def test_an_agent_that_takes_messages_gets_one_mid_run():
    """An ACP-like agent reads its inbox while it works: no new attempt is needed."""
    # Trigger the meta-agent via a job failure (not verdict-fail) while code is running.
    from app.services import agent_inbox

    runner = FakeRunner()
    release = runner.hold("code")
    read: list[str] = []

    async def acp_like(job, attempt, payload, started):
        if job.id != "code":
            return await runner(job, attempt, payload, started)
        await started("child-code-1")
        runner.started["code"].set()
        await release.wait()
        read.extend(m["text"] for m in agent_inbox.take_messages("child-code-1"))
        return F(summary="done with B")

    # other fails (infra error) → meta-agent rewinds other AND messages code
    runner.script["other"] = [JobOutcome(status="failed", error="infra error")]
    meta = ScriptedMeta(
        _PARTS,
        [
            {"kind": "rewind", "job_ids": ["other"], "text": "try again"},
            {"kind": "message", "job_id": "code", "text": "also cover B"},
        ],
        finish(),
    )
    h = Harness(_cfg(limits={"max_retries": 0}), meta, runner)
    h.hub.configure(job_runner=acp_like, deliver_answer=h.hub.deliver_answer)
    task = asyncio.create_task(h.advance())
    await asyncio.wait_for(runner.started["code"].wait(), 5)
    for _ in range(200):
        if agent_inbox.messages.get("child-code-1"):
            break
        await asyncio.sleep(0.01)
    release.set()
    assert await task == "completed"
    assert read == ["also cover B"]
    assert len(h.job("code").attempts) == 1


async def test_a_message_the_agent_never_read_runs_the_job_again_with_it():
    # Trigger the meta-agent via a job failure (not verdict-fail) while code is running.
    runner = FakeRunner()
    release = runner.hold("code")
    runner.script["other"] = [JobOutcome(status="failed", error="infra error")]
    meta = ScriptedMeta(
        _PARTS,
        [
            {"kind": "rewind", "job_ids": ["other"], "text": "try again"},
            {"kind": "message", "job_id": "code", "text": "also cover B"},
        ],
        finish(),
    )
    h = Harness(_cfg(limits={"max_retries": 0}), meta, runner)
    task = asyncio.create_task(h.advance())
    await asyncio.wait_for(runner.started["code"].wait(), 5)
    from app.services import agent_inbox
    for _ in range(200):
        if agent_inbox.messages.get("child-code-1"):
            break
        await asyncio.sleep(0.01)
    release.set()
    assert await task == "completed"
    assert runner.ran("code") == 2
    assert h.job("code").attempts[1].reason == "message"
    assert "also cover B" in runner.payload("code", 2)["feedback"]


# ─── deterministic coder ⇄ validator loop ────────────────────────────────────


async def test_verdict_fail_routes_to_handback_to_and_reruns_coder_and_validator():
    """verdict:fail rewinds the execution job in handback_to without meta-agent."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"qa": [F(verdict="fail", feedback="needs tests", handback_to=["code"]), F(verdict="pass")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["code", "qa", "code", "qa"]
    assert h.job("code").attempts[1].reason == "rewind"
    assert any("needs tests" in n for n in runner.payload("code", 2)["notes"])
    assert h.state.review_rounds == {"code": 1}  # R14: keyed by execution target, not validator
    assert meta.kinds() == [["start"], ["phase_done"]]  # no change_request


async def test_verdict_fail_defaults_to_validator_deps_when_no_handback_to():
    """when handback_to is absent, the engine rewinds the validator's direct execution deps."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"qa": [F(verdict="fail", feedback="broken"), F(verdict="pass")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["code", "qa", "code", "qa"]


async def test_verdict_fail_in_failed_attempt_is_not_retried():
    """A QA agent that returns verdict:fail with status=failed is treated as a review result."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        finish(),
    )
    # qa returns status=failed (infra perspective) but output has verdict:fail — the SupplyCommander#17 bug
    runner = FakeRunner({"qa": [
        JobOutcome(status="failed", output={"verdict": "fail", "feedback": "MCP upgrade needed"}, error="agent exited 1"),
        F(verdict="pass"),
    ]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    # qa ran twice (not three times as a plain retry): once to review, once after coder fixed
    assert runner.ran("qa") == 2
    assert runner.ran("code") == 2
    assert h.job("qa").attempts[0].reason != "retry"  # first attempt was not retried
    # the coder's second attempt received the validator feedback in its notes
    assert any("MCP upgrade needed" in n for n in runner.payload("code", 2)["notes"])


async def test_review_rounds_loop_limit_leads_to_needs_human_in_bypass():
    """When max_review_rounds is exhausted, the step ends as needs_human (not failed)."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
    )
    # qa always fails: rounds will be exhausted
    runner = FakeRunner({"qa": [F(verdict="fail", feedback="still wrong")] * 10})
    h = Harness(_cfg(automation="bypass", limits={"max_review_rounds": 2}), meta, runner)
    assert await h.advance() == "needs_human"  # R5: distinct status, not "completed"
    assert h.state.needs_human is True
    assert "code" in (h.state.needs_human_question or "")  # R14: mentions execution target
    assert h.state.review_rounds["code"] == 2  # R14: keyed by execution target
    # meta was not consulted about the verdict-fail (deterministic engine)
    assert meta.kinds() == [["start"]]


async def test_infra_error_on_validation_job_still_retried():
    """A plain infrastructure failure (no verdict:fail in output) is retried normally."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"qa": [
        JobOutcome(status="failed", error="agent crashed"),   # infra error (no verdict in output)
        F(verdict="pass"),
    ]})
    h = Harness(_cfg(limits={"max_retries": 2}), meta, runner)
    assert await h.advance() == "completed"
    # qa retried once after crash, then passed — code not rewound
    assert runner.ran("qa") == 2
    assert runner.ran("code") == 1
    assert h.job("qa").attempts[1].reason == "retry"


async def test_bypass_mode_meta_repair_failure_routes_to_needs_human():
    """In bypass mode, an unrecoverable meta-agent answer ends the step as needs_human."""
    from app.infrastructure.orchestration.dynamic.engine import JobDag
    from app.infrastructure.orchestration.dynamic.meta_agent import DispatcherError

    class AlwaysFailsMeta:
        usage: dict = {}
        async def decide(self, view, validate):
            raise DispatcherError("cannot decide: too complex")

    meta = AlwaysFailsMeta()
    runner = FakeRunner({"code": [F(summary="done")]})
    h = Harness(_cfg(automation="bypass"), meta, runner)
    # start → meta fails → needs_human
    assert await h.advance() == "needs_human"  # R5: distinct status
    assert h.state.needs_human is True
    assert "cannot decide" in (h.state.needs_human_question or "")


async def test_needs_human_in_result_of():
    """result_of() exposes needs_human, approved=False, and status 'needs_human' when set."""
    from app.infrastructure.orchestration.dynamic.engine import result_of

    # R5: distinct status, approved=False
    state = DynamicRunState(step_id="s", status="needs_human", needs_human=True, needs_human_question="why?")
    out = result_of(state)
    assert out["needs_human"] is True
    assert out["needs_human_question"] == "why?"
    assert out["approved"] is False
    assert out["status"] == "needs_human"

    state2 = DynamicRunState(step_id="s")
    out2 = result_of(state2)
    assert "needs_human" not in out2
    assert "approved" not in out2


# ─── new tests for R3, R5, R6, R7, R8, R9, R10, R14 ─────────────────────────


def test_no_ask_human_in_bypass_prompt():
    """In bypass mode, nobody is told to ask a human: not in system, user prompt or repair messages."""
    from app.infrastructure.orchestration.dynamic.meta_agent import MetaView, render_view

    def mentions_human_ask(text: str) -> bool:
        low = text.lower()
        return "ask a human" in low or "ask_human" in low

    cfg_bypass = _cfg(automation="bypass")
    view = MetaView(request="test", config=cfg_bypass, roster="", dag=DynamicRunState(step_id="x"), situations=[])
    prompt = render_view(view)
    assert not mentions_human_ask(prompt), "ask_human must not appear in bypass prompt"
    assert "needs_human" in prompt, "needs_human must appear in bypass prompt"

    seen: list[tuple[str, str]] = []
    answers = iter(['{"summary": "x", "actions": []}', '{"summary": "x", "actions": [{"kind": "finish", "text": "ok"}]}'])

    async def llm(system: str, user: str):
        seen.append((system, user))
        return next(answers), None

    import asyncio

    dag = JobDag(config=cfg_bypass, state=DynamicRunState(step_id="x"), meta=LlmMetaAgent(llm), roster="", request="r", run_id="r1")
    # A blocked job's situation, so validate() produces its own repair wording too.
    job = Job(id="code", category="execution", agent_id="coder", prompt="p", status="waiting")
    dag.state.jobs.append(job)
    sit = [Situation(kind="failure", job_id="code")]
    asyncio.run(LlmMetaAgent(llm).decide(
        MetaView("r", cfg_bypass, "", dag.state, sit), lambda d: dag.validate(d, sit) if d.actions else ["the decision has no actions"],
    ))
    assert len(seen) == 2
    for system, user in seen:
        assert not mentions_human_ask(system) and not mentions_human_ask(user)

    # validate() repair messages are mode specific
    wrong = MetaDecision(actions=[MetaAction(kind="message", job_id="other", text="hi")])
    dag.state.jobs.append(Job(id="other", category="execution", agent_id="coder", prompt="p"))
    errors = dag.validate(wrong, sit)
    assert errors and not any(mentions_human_ask(e) for e in errors)
    phase = dag.validate(MetaDecision(actions=[MetaAction(kind="message", job_id="other", text="hi")]), [Situation(kind="phase_done")])
    assert phase and not any(mentions_human_ask(e) for e in phase)

    cfg_plan = _cfg(automation="plan")
    view2 = MetaView(request="test", config=cfg_plan, roster="", dag=DynamicRunState(step_id="x"), situations=[])
    prompt2 = render_view(view2)
    assert "ask_human" in prompt2, "ask_human must appear in non-bypass prompt"
    assert "needs_human" not in prompt2, "needs_human must not appear in non-bypass prompt"


async def test_sibling_validator_reset_on_handback():
    """When code is rewound, sibling validators that already passed are also cascade-reset (R6)."""
    # code, qa and qa2 are planned; qa2 fails → code rewound → qa is also reset (cascade)
    meta = ScriptedMeta(
        add(
            _job("code", "execution", "coder"),
            _job("qa", "validation", "tester", ["code"]),
            _job("qa2", "validation", "tester", ["code"]),
        ),
        finish(),
    )
    runner = FakeRunner({
        "qa": [F(verdict="pass"), F(verdict="pass")],
        "qa2": [F(verdict="fail", feedback="needs tests", handback_to=["code"]), F(verdict="pass")],
    })
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    # With cascade-reset: code ran twice, qa ran twice (reset as sibling), qa2 ran twice
    assert runner.ran("code") == 2
    assert runner.ran("qa") == 2   # R6: sibling validator was reset
    assert runner.ran("qa2") == 2


async def test_handback_to_self_is_ignored_fallback_to_deps():
    """When handback_to includes the validator itself, it is filtered out; engine falls back to deps (R10)."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        finish(),
    )
    # qa tries to hand back to itself — should be filtered (R10), fallback to code (dep)
    runner = FakeRunner({"qa": [
        F(verdict="fail", feedback="needs tests", handback_to=["qa"]),
        F(verdict="pass"),
    ]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    # Fallback to code (the dep) instead of qa itself → code ran twice
    assert runner.ran("code") == 2


async def test_unchanged_head_sha_escalates_to_needs_human():
    """When the coder reports the same head_sha it reported before rewind, escalate to needs_human (R7)."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
    )
    runner = FakeRunner({
        "code": [
            F(summary="v1", head_sha="abc123"),
            F(summary="v1-rework", head_sha="abc123"),  # same sha! coder pushed nothing
        ],
        "qa": [F(verdict="fail", feedback="still wrong")],
    })
    h = Harness(_cfg(automation="bypass"), meta, runner)
    assert await h.advance() == "needs_human"  # R5: distinct status
    assert h.state.needs_human is True
    assert "abc123" in (h.state.needs_human_question or "")
    # qa should not run a second time (coder didn't push anything new)
    assert runner.ran("qa") == 1


async def test_review_rounds_exhaustion_non_bypass_raises_failure_situation():
    """In non-bypass mode, review round exhaustion raises a failure situation (not needs_human) (R8)."""
    # meta-agent is consulted for the failure situation and fails the run
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        {"kind": "fail", "text": "review budget exhausted, cannot proceed"},
    )
    runner = FakeRunner({"qa": [F(verdict="fail", feedback="still wrong")] * 5})
    h = Harness(_cfg(automation="auto", limits={"max_review_rounds": 1}), meta, runner)
    assert await h.advance() == "failed"
    assert "review budget exhausted" in (h.state.error or "")


def test_needs_human_must_be_only_action():
    """needs_human must be the only action in a decision; mixed decisions are rejected (R9)."""
    from app.infrastructure.orchestration.dynamic.engine import JobDag
    from app.domain.models.dynamic import DynamicRunState

    state = DynamicRunState(step_id="x")
    cfg = _cfg(automation="bypass")

    class DummyMeta:
        usage: dict = {}

    dag = JobDag(config=cfg, state=state, meta=DummyMeta(), roster="", request="r", run_id="r1")
    from app.infrastructure.orchestration.dynamic.meta_agent import MetaDecision, MetaAction

    # needs_human alone: valid
    d1 = MetaDecision(actions=[MetaAction(kind="needs_human", text="help")])
    errors = dag.validate(d1, [])
    assert not any("must be the only" in e for e in errors)

    # needs_human + finish: invalid
    d2 = MetaDecision(actions=[
        MetaAction(kind="needs_human", text="help"),
        MetaAction(kind="finish", text="done"),
    ])
    errors2 = dag.validate(d2, [])
    assert any("must be the only" in e for e in errors2)


def test_review_rounds_survive_save_load():
    """review_rounds (per execution target) round-trip through JSON (R14)."""
    state = DynamicRunState(step_id="x", review_rounds={"code": 2, "code2": 1})
    raw = state.model_dump(mode="json")
    loaded = DynamicRunState.model_validate(raw)
    assert loaded.review_rounds == {"code": 2, "code2": 1}


def test_job_head_sha_and_validator_last_sha_survive_save_load():
    """head SHA tracking fields round-trip through JSON (R7)."""
    state = DynamicRunState(
        step_id="x",
        job_head_sha={"code": "abc123"},
        validator_last_sha={"qa": "abc123"},
    )
    raw = state.model_dump(mode="json")
    loaded = DynamicRunState.model_validate(raw)
    assert loaded.job_head_sha == {"code": "abc123"}
    assert loaded.validator_last_sha == {"qa": "abc123"}


# ─── review fixes: escalation by mode, head_sha, old runs, retry reset ───────


async def test_stale_sha_in_non_bypass_raises_a_failure_situation():
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
        {"kind": "fail", "text": "giving up"},
    )
    runner = FakeRunner({
        "code": [F(summary="v1", head_sha="abc"), F(summary="v2", head_sha="abc")],
        "qa": [F(verdict="fail", feedback="wrong")],
    })
    h = Harness(_cfg(automation="auto"), meta, runner)
    assert await h.advance() == "failed"
    assert not h.state.needs_human
    assert meta.kinds()[1] == ["failure"] and "abc" in meta.views[1].situations[0].detail["error"]


async def test_no_targets_in_non_bypass_raises_a_failure_situation_and_in_bypass_needs_human():
    def build(mode: str):
        meta = ScriptedMeta(
            add(_job("code", "execution", "coder"), _job("qa", "validation", "tester")),
            {"kind": "fail", "text": "giving up"},
        )
        runner = FakeRunner({"qa": [F(verdict="fail", feedback="wrong")]})
        return meta, Harness(_cfg(automation=mode), meta, runner)

    meta, h = build("auto")
    assert await h.advance() == "failed"
    assert meta.kinds()[1] == ["failure"] and not h.state.needs_human
    meta, h = build("bypass")
    assert await h.advance() == "needs_human"
    assert "no execution targets" in (h.state.needs_human_question or "")


async def test_rework_without_head_sha_escalates_only_when_one_was_reported_before():
    def build(mode: str, first: dict):
        meta = ScriptedMeta(
            add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])),
            {"kind": "fail", "text": "giving up"},
            finish(),
        )
        runner = FakeRunner({"code": [F(summary="v1", **first), F(summary="v2")],
                             "qa": [F(verdict="fail", feedback="wrong"), F(verdict="pass")]})
        return meta, Harness(_cfg(automation=mode), meta, runner)

    _, h = build("bypass", {"head_sha": "abc"})
    assert await h.advance() == "needs_human"
    assert "head_sha" in (h.state.needs_human_question or "")
    meta, h = build("auto", {"head_sha": "abc"})
    assert await h.advance() == "failed"
    assert meta.kinds()[1] == ["failure"]
    # never reported (not a git repo): the rework proceeds as before
    meta = ScriptedMeta(add(_job("code", "execution", "coder"), _job("qa", "validation", "tester", ["code"])), finish())
    runner = FakeRunner({"qa": [F(verdict="fail", feedback="wrong"), F(verdict="pass")]})
    h = Harness(_cfg(automation="bypass"), meta, runner)
    assert await h.advance() == "completed"
    assert "head_sha" in runner.payload("code", 2)["instructions"]


def test_needs_human_closes_open_decisions():
    state = DynamicRunState(step_id="x")
    state.decisions.append(Decision(id="d1", kind="plan", summary="old gate"))
    dag = JobDag(config=_cfg(automation="bypass"), state=state, meta=None, roster="", request="r", run_id="r1")
    dag._needs_human("q")
    assert state.open_decisions() == []
    assert state.decisions[0].approved is False and "needs_human" in state.decisions[0].reason


def test_reset_for_retry_clears_needs_human_and_review_tracking():
    state = DynamicRunState(
        step_id="x", needs_human=True, needs_human_question="q", status="needs_human", review_rounds={"code": 3},
        job_head_sha={"code": "a"}, validator_last_sha={"qa": "a"},
    )
    out = DynamicRunState.model_validate(reset_for_retry(state.model_dump(mode="json")))
    assert out.needs_human is False and not out.needs_human_question
    assert out.review_rounds == {} and out.job_head_sha == {} and out.validator_last_sha == {}


async def test_old_run_with_a_persisted_change_request_situation_can_be_consulted():
    from app.infrastructure.orchestration.dynamic.meta_agent import render_view

    raw = DynamicRunState(step_id="x", situations=[Situation(kind="change_request", job_id="qa", detail={"feedback": "no"})]).model_dump(mode="json")
    state = DynamicRunState.model_validate(raw)
    view = MetaView("r", _cfg(automation="auto"), "", state, list(state.situations))
    assert "change_request (job qa)" in render_view(view)

    async def llm(system, user):
        return '{"summary": "s", "actions": [{"kind": "finish", "text": "ok"}]}', None

    decision = await LlmMetaAgent(llm).decide(view, lambda d: [])
    assert decision.actions[0].kind == "finish"


async def test_ask_mode_gates_a_rearrangement_after_a_job_failure():
    """Ported: a meta-agent rewind (now only after failures/needs_help, not verdict fail) still needs approval in ask mode."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        {"kind": "rewind", "job_ids": ["code"], "text": "fix it"},
        finish(),
    )
    runner = FakeRunner({"code": [JobOutcome(status="failed", error="crash"), F(summary="v2")]})
    h = Harness(_cfg(automation="ask", limits={"max_retries": 0}), meta, runner)
    assert await h.advance() == "gate"                       # plan
    assert await h.advance({"approved": True}) == "gate"     # rewind
    assert h.state.open_decisions()[0].kind == "rearrange"
    assert await h.advance({"approved": True}) == "completed"


async def test_meta_rewinds_to_the_researcher_after_a_coder_asks_for_help_and_everything_after_reruns():
    """Ported: the meta-agent can still rewind further back than the coder (to the researcher)."""
    def rewind_to_research(view: MetaView) -> dict:
        s = view.situations[0]
        assert s.kind == "needs_help" and s.job_id == "code"
        return {"kind": "rewind", "job_ids": ["research", "code"], "text": "Find out how X streams."}

    meta = ScriptedMeta(
        add(_job("research", "planning", "researcher"), _job("code", "execution", "coder", ["research"]),
            _job("review", "validation", "tester", ["code"])),
        rewind_to_research,
        finish(),
    )
    runner = FakeRunner({"code": [F(summary="stuck", delegate="how does X stream?"), F(summary="v2")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["research", "code", "research", "code", "review"]
    assert "how X streams" in runner.payload("research", 2)["feedback"]
    assert h.state.rearrangements == 1


async def test_a_finished_coders_handoff_to_its_validator_is_a_note_not_a_request_for_help():
    """A coder that pushed and "delegates" to the QA job that runs next anyway is done: no meta-agent, no rerun."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"code": [F(summary="done", head_sha="abc123",
                                    delegate="review should rerun build, lint and tests on abc123")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["code", "review"]
    assert meta.kinds() == [["start"], ["phase_done"]]
    assert any("rerun build, lint and tests" in n for n in runner.payload("review", 1)["notes"])


async def test_a_handoff_addressed_to_the_validators_agent_is_a_note_too():
    """Agents name the agent ("tester: review …") as often as the job id."""
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        finish(),
    )
    runner = FakeRunner({"code": [F(summary="done", head_sha="abc123",
                                    delegate="tester: check the final diff and verify CI on abc123")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert [c[0] for c in runner.calls] == ["code", "review"]
    assert meta.kinds() == [["start"], ["phase_done"]]


async def test_a_blocked_coder_without_a_push_still_asks_for_help():
    meta = ScriptedMeta(
        add(_job("code", "execution", "coder"), _job("review", "validation", "tester", ["code"])),
        {"kind": "answer", "job_id": "code", "text": "use the v2 API"},
        finish(),
    )
    runner = FakeRunner({"code": [F(summary="blocked", delegate="review: which API version should I target?"),
                                  F(summary="done", head_sha="abc123")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert meta.kinds()[1] == ["needs_help"]


async def test_a_placeholder_delegate_is_no_request():
    meta = ScriptedMeta(add(_job("code", "execution", "coder")), finish())
    runner = FakeRunner({"code": [F(summary="done", delegate="None")]})
    h = Harness(_cfg(), meta, runner)
    assert await h.advance() == "completed"
    assert meta.kinds() == [["start"], ["phase_done"]]
