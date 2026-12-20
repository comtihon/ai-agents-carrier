"""The job DAG as a LangGraph graph, driven by events.

    START ─► schedule ─┬─► wait ──┐     (attempts running: take the next events)
               ▲       ├─► gate ──┤     (a decision waits for a human: interrupt)
               │       └─► END    │     (completed or failed)
               └──────────────────┘

``schedule`` folds events and a gate's resolution into the DAG through
``JobDag`` — which consults the meta-agent whenever something needs a
decision — and carries out the result: it launches attempts on the step's
``JobHub``, stops the ones the meta-agent stopped and delivers answers to
agents waiting on a question. ``wait`` takes the next events from the hub as
they come, one finished attempt or one question at a time, so nothing waits
for the slowest agent. Loops — a validator's change request rewinding the DAG,
an answered question, a retry — are ``schedule`` launching the next attempt of
the same job.

The DAG lives in the graph's state and is checkpointed at every step, so a run
paused at a gate resumes where it stopped. The ``persist`` callback mirrors it
onto the run document for the UI.
"""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable
from typing import Annotated, Any, TypedDict

from langgraph.graph import END, START, StateGraph
from langgraph.types import Command, interrupt

from app.domain.models.dynamic import DynamicConfig, DynamicRunState
from app.infrastructure.orchestration.dynamic.engine import JobDag, LostAttempt, parse_event
from app.infrastructure.orchestration.dynamic.hub import JobHub
from app.infrastructure.orchestration.dynamic.meta_agent import MetaAgent
from app.infrastructure.orchestration.dynamic.quota import DynamicQuota
from app.infrastructure.orchestration.usage_limits import UsageLimitPolicy, clock

logger = logging.getLogger(__name__)

Persist = Callable[[DynamicRunState], Awaitable[None]]

# How long ``wait`` sleeps before checking whether the run was stopped.
WAKE_SECONDS = 30.0


def _collect(left: list[dict[str, Any]] | None, right: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    """Events append; ``None`` clears the list once ``schedule`` took them."""
    if right is None:
        return []
    return [*(left or []), *right]


def _append(left: list[dict[str, Any]] | None, right: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    return [*(left or []), *(right or [])]


class JobGraphState(TypedDict, total=False):
    dag: dict[str, Any]
    events: Annotated[list[dict[str, Any]], _collect]
    resolution: dict[str, Any] | None
    # Every human decision taken at a gate, oldest first.
    approvals: Annotated[list[dict[str, Any]], _append]


def gate_payload(state: DynamicRunState, config: DynamicConfig) -> dict[str, Any]:
    decisions = state.open_decisions()
    return {
        "automation": config.automation,
        "decisions": [d.model_dump(mode="json") for d in decisions],
        # A one-line text for the generic approval panel and Slack.
        "plan": "\n".join(f"[{d.kind}] {d.summary}" for d in decisions),
    }


def build_job_graph(
    *,
    config: DynamicConfig,
    meta: MetaAgent,
    roster: str,
    request: str,
    run_id: str,
    hub: JobHub,
    persist: Persist | None = None,
    stop_check: Callable[[], Awaitable[bool]] | None = None,
    workspace: dict[str, Any] | None = None,
    checkpointer: Any = None,
    wake_seconds: float = WAKE_SECONDS,
    runtime_keys: dict[str, str] | None = None,
    limit_policy: UsageLimitPolicy | None = None,
    quota: DynamicQuota | None = None,
    agent_ids: list[str] | None = None,
):
    """Compile the job graph for one dynamic step.

    Without a checkpointer the graph is meant to run as a subgraph: called from
    a node of the workflow graph it checkpoints under that node, and a gate's
    interrupt pauses the whole workflow.

    *quota* connects the step to the runtime quota queue: jobs whose runtime
    is out of quota fail the run or wait in its queue, and when nothing but
    such jobs is left the run is parked instead of waiting here. Without it
    (tests) a job that hit a limit waits in this process until its resume time.
    """

    def job_dag(dag_state: DynamicRunState) -> JobDag:
        return JobDag(
            config=config, state=dag_state, meta=meta, roster=roster, request=request, run_id=run_id,
            workspace=workspace, runtime_keys=runtime_keys, limit_policy=limit_policy,
            fail_on_quota=quota.fail_on_quota if quota is not None else False,
        )

    def quota_keys(dag: JobDag, dag_state: DynamicRunState) -> list[str]:
        ids = [*(agent_ids or []), *(e.agent_id for e in config.agent_pool), *(j.agent_id for j in dag_state.jobs)]
        return [dag.quota_key(a) for a in dict.fromkeys(ids)]

    async def schedule(state: JobGraphState) -> Command:
        dag_state = DynamicRunState.model_validate(state["dag"])
        dag = job_dag(dag_state)
        events = [parse_event(e) for e in state.get("events") or []]
        stopped = bool(stop_check is not None and await stop_check())
        if quota is not None:
            dag.blocked = await quota.blocked(quota_keys(dag, dag_state))
        step = await dag.schedule(events=events, resolution=state.get("resolution"), stopped=stopped)
        if persist is not None:
            await persist(dag_state)
        if quota is not None:
            await quota.apply(dag)
        for ref in step.cancels:
            hub.cancel(ref.job_id, ref.attempt)
        for delivery in step.deliveries:
            await hub.deliver(delivery)
        for message in step.messages:
            hub.send_message(message)
        for launch in step.launches:
            hub.launch(launch)
        update: dict[str, Any] = {"dag": dag_state.model_dump(mode="json"), "events": None, "resolution": None}
        if step.status == "gate":
            return Command(update=update, goto="gate")
        if step.status == "run":
            return Command(update=update, goto="wait")
        return Command(update=update, goto=END)

    async def wait(state: JobGraphState) -> dict[str, Any]:
        dag_state = DynamicRunState.model_validate(state["dag"])
        running = [(j.id, j.last.n) for j in dag_state.running() if j.last is not None]
        # Attempts without a live task (the process restarted): adopt what they
        # recorded before the restart, or report them lost so they run again.
        orphans: list[dict[str, Any]] = []
        for job_id, n in running:
            if hub.alive(job_id, n):
                continue
            done = hub.recorded_result(job_id, n)
            orphans.append(done.model_dump(mode="json") if done is not None else LostAttempt(job_id=job_id, attempt=n).model_dump(mode="json"))
        if orphans:
            return {"events": orphans}
        # Jobs waiting out a usage limit: wake up when the first may start.
        # The time is in the DAG (checkpointed, mirrored on the run), so a
        # restarted or taken-over run waits only what is left of it.
        dag = job_dag(dag_state)
        wake = dag.wake_at()
        if not running and wake is None:
            return {"events": []}
        if not running and quota is not None and not quota.fail_on_quota:
            # Only jobs waiting for quota are left: nothing to wait for here.
            keys = dag.limited_keys()
            admitted = await quota.admitted(keys)
            if admitted:
                # The queue let this run use these runtimes again (it resumed it).
                dag.lift(admitted)
                if persist is not None:
                    await persist(dag_state)
                return {"dag": dag_state.model_dump(mode="json"), "events": []}
            if keys:
                await quota.park(keys)
        while True:
            timeout = wake_seconds
            if wake is not None:
                remaining = (wake - clock().now()).total_seconds()
                if remaining <= 0:
                    return {"events": []}
                timeout = min(timeout, remaining)
            if running:
                events = await hub.next_events(timeout=timeout)
                if events:
                    return {"events": events}
            else:
                await clock().sleep(timeout)
            if stop_check is not None and await stop_check():
                return {"events": []}

    def gate(state: JobGraphState) -> dict[str, Any]:
        dag_state = DynamicRunState.model_validate(state["dag"])
        logger.info("dynamic step '%s' waiting for a decision", dag_state.step_id)
        decision = interrupt({"type": "dynamic_approval", "step_id": dag_state.step_id, **gate_payload(dag_state, config)})
        if not isinstance(decision, dict):
            decision = {"approved": bool(decision)}
        record = {
            "step_id": dag_state.step_id,
            "approved": decision.get("approved", False),
            "reason": decision.get("reason"),
            "corrections": decision.get("corrections") or None,
            "approver_name": decision.get("approver_name"),
            "approver_id": decision.get("approver_id"),
            "approver_source": decision.get("approver_source"),
            "decided_at": decision.get("decided_at"),
        }
        return {"resolution": decision, "approvals": [record]}

    sg = StateGraph(JobGraphState)
    sg.add_node("schedule", schedule, destinations=("wait", "gate", END))
    sg.add_node("wait", wait)
    sg.add_node("gate", gate)
    sg.add_edge(START, "schedule")
    sg.add_edge("wait", "schedule")
    sg.add_edge("gate", "schedule")
    return sg.compile(checkpointer=checkpointer)


def initial_input(dag: DynamicRunState) -> JobGraphState:
    return {"dag": dag.model_dump(mode="json"), "events": [], "resolution": None, "approvals": []}
