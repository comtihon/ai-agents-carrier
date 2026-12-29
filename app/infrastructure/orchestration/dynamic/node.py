"""Workflow-graph wiring for ``type: dynamic`` steps.

A dynamic step is one node of the workflow graph that runs the job graph
(``graph.py``) as a LangGraph subgraph, orchestrated by the meta-agent
(``meta_agent.py``). The subgraph checkpoints under that node, and a gate's
``interrupt()`` inside it pauses the whole workflow: the run shows
``waiting_approval`` at the dynamic step, the approvals panel and
approve/reject work unchanged, and ``Command(resume=...)`` on the workflow
resumes the subgraph exactly where it stopped. Attempts running at the time
keep running on the step's ``JobHub``; their results wait for the resume.

Each job attempt runs as a child ``GraphRun`` (kind="job") through the same
``execute_agent_step`` every static agent step uses — runtimes, warm pods,
addons, meta-LLM quality gate, progress and clarify callbacks included. The
child run id is what gives parallel instances of one agent distinct pods.
"""

from __future__ import annotations

import asyncio
import logging
import uuid
from datetime import datetime, timezone
from collections.abc import Awaitable, Callable
from typing import TYPE_CHECKING, Any

from app.domain.exceptions import RunOwnershipLostError
from app.domain.models.dynamic import DynamicConfig, DynamicRunState, Job, JobAttempt
from app.infrastructure.orchestration.dynamic.dispatcher import build_llm_call, build_roster, validate_jobs
from app.infrastructure.orchestration.dynamic.engine import (
    OUTPUT_FIELDS,
    REQUIRED_FIELDS,
    AttemptResult,
    JobOutcome,
    result_of,
)
from app.infrastructure.orchestration.dynamic.graph import build_job_graph, initial_input
from app.infrastructure.orchestration.dynamic.hub import drop_hub, hub_for
from app.infrastructure.orchestration.dynamic.meta_agent import LlmMetaAgent
from app.infrastructure.orchestration.dynamic.quota import DynamicQuota
from app.infrastructure.orchestration.usage_limits import (
    QuotaParked,
    UsageLimitError,
    UsageLimitPolicy,
    classify_error,
    classify_usage_limit,
    clock,
    limit_text,
    llm_quota_key,
    mark_runner_limited,
    once,
    parse_iso,
    runtime_answered,
    runtime_info,
    runtime_key,
    save_pause,
)

if TYPE_CHECKING:  # pragma: no cover
    from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner

logger = logging.getLogger(__name__)

# Supersteps one pass of the job graph may take (two per event). The DAG's own
# budgets — jobs, retries, rearrangements, replans — are what bound the loops.
RECURSION_LIMIT = 100_000


def output_key(step: dict[str, Any]) -> str:
    return step.get("output_key") or step["id"]


def state_fields(step: dict[str, Any]) -> dict[str, Any]:
    """State keys a dynamic step writes; LangGraph drops undeclared keys."""
    if step.get("type") != "dynamic":
        return {}
    fields: dict[str, Any] = {output_key(step): Any}
    mapping = step.get("output_mapping")
    if isinstance(mapping, dict):
        for wf_key in mapping.values():
            fields[str(wf_key)] = Any
    return fields


def lifted_outputs(step: dict[str, Any], result: dict[str, Any]) -> dict[str, Any]:
    """Top-level state keys of ``output_mapping`` ({result key: state key}).

    ``approved`` is True only for a completed step that did not end in
    ``needs_human``; ``needs_human`` is always a bool and the question a string,
    so routes and ``on_finish`` conditions can read them on every outcome.
    """
    mapping = step.get("output_mapping")
    if not isinstance(mapping, dict) or not mapping:
        return {}
    needs_human = bool(result.get("needs_human"))
    source = {
        "approved": result.get("status") == "completed" and not needs_human,
        "needs_human": needs_human,
        "needs_human_question": "",
        **result,
    }
    return {str(wf_key): source.get(src) for src, wf_key in mapping.items()}


class _RunStore:
    """Mirrors the DAG onto the parent run without clobbering concurrent writes."""

    def __init__(self, run: Any, repo: Any, step_id: str) -> None:
        self.run = run
        self.repo = repo
        self.step_id = step_id
        self._lock = asyncio.Lock()
        # agent id → its runtime's quota key (set by the node).
        self.runtime_keys: dict[str, str] = {}

    def key_of(self, agent_id: str) -> str:
        return self.runtime_keys.get(agent_id) or f"agent:{agent_id}"

    def _raw(self) -> dict[str, Any] | None:
        return (getattr(self.run, "dynamic", None) or {}).get(self.step_id) if self.run is not None else None

    def load(self) -> DynamicRunState:
        raw = self._raw()
        return DynamicRunState.model_validate(raw) if raw else DynamicRunState(step_id=self.step_id)

    async def save(self, state: DynamicRunState) -> None:
        async with self._lock:
            await self._write(state.model_dump(mode="json"))
        await self._mirror_pause(state)

    async def _mirror_pause(self, state: DynamicRunState) -> None:
        """The run's ``pause``: the step's jobs waiting out a usage limit, if any."""
        from app.domain.models.graph_run import RunPause

        current = getattr(self.run, "pause", None) if self.run is not None else None
        waiting = [
            j for j in state.jobs
            if j.status == "pending" and j.pending_reason == "usage_limit" and j.resume_at is not None
        ]
        if not waiting:
            if current is not None and current.step_id == self.step_id:
                await save_pause(self.run, self.repo, None)
            return
        first = min(waiting, key=lambda j: j.resume_at)  # type: ignore[arg-type,return-value]
        info = next((a.usage_limit for a in reversed(first.attempts) if a.usage_limit), None) or {}
        pause = RunPause(
            step_id=self.step_id,
            key=self.key_of(first.agent_id),
            job_ids=[j.id for j in waiting],
            agent_id=first.agent_id,
            message=str(info.get("message") or ""),
            resets_at=parse_iso(info.get("resets_at")),
            resume_at=first.resume_at,  # type: ignore[arg-type]
            since=min((j.limit_since or j.resume_at) for j in waiting),  # type: ignore[type-var]
            waits=first.limit_waits,
        )
        if current is not None and current.model_dump() == pause.model_dump():
            return
        await save_pause(self.run, self.repo, pause)

    async def record_attempt(self, job_id: str, n: int, child_run_id: str | None, result: AttemptResult | None) -> None:
        """Note an attempt's child run, then its result, on the mirrored DAG."""
        async with self._lock:
            raw = self._raw()
            if not raw:
                return
            state = DynamicRunState.model_validate(raw)
            job = state.job(job_id)
            attempt = next((a for a in job.attempts if a.n == n), None) if job is not None else None
            if attempt is None:
                return
            attempt.child_run_id = child_run_id or attempt.child_run_id
            if result is not None:
                attempt.status = result.status  # type: ignore[assignment]
                attempt.output = result.output
                attempt.error = result.error
                attempt.questions = result.questions
                attempt.needs_human = result.needs_human
                attempt.finished_at = datetime.now(timezone.utc)
            await self._write(state.model_dump(mode="json"))

    def recorded(self, job_id: str, n: int) -> AttemptResult | None:
        """The result an attempt already reported, if a replayed wave reaches it again."""
        raw = self._raw()
        if not raw:
            return None
        job = DynamicRunState.model_validate(raw).job(job_id)
        attempt = next((a for a in job.attempts if a.n == n), None) if job is not None else None
        if attempt is None or attempt.finished_at is None or attempt.status not in ("finished", "failed", "needs_input"):
            return None
        return AttemptResult(
            status=attempt.status, output=attempt.output, error=attempt.error, questions=attempt.questions,
            needs_human=attempt.needs_human, job_id=job_id, attempt=n, child_run_id=attempt.child_run_id,
        )

    async def _write(self, data: dict[str, Any]) -> None:
        if self.run is None:
            return
        # The run object is shared with the stream loop: keep it current so
        # its own full-document writes carry the DAG too.
        self.run.dynamic = {**(self.run.dynamic or {}), self.step_id: data}
        if self.repo is None:
            return
        try:
            set_dynamic = getattr(self.repo, "set_dynamic", None)
            if set_dynamic is not None:
                await set_dynamic(self.run.id, self.step_id, data, epoch=self.run.epoch)
            else:
                self.run.touch()
                await self.repo.update(self.run)
        except RunOwnershipLostError:
            # Another replica runs this now: stop, do not log it as a failure.
            raise
        except Exception:
            logger.exception("dynamic step '%s': failed to persist DAG", self.step_id)


def _questions_from_interrupt(exc: BaseException) -> list[str]:
    questions: list[str] = []
    for item in exc.args[0] if exc.args and isinstance(exc.args[0], (list, tuple)) else []:
        value = getattr(item, "value", item)
        if isinstance(value, dict):
            questions += [str(q) for q in value.get("questions") or []]
    return questions or ["The agent needs more information to continue."]


def make_job_runner(
    runner: "YamlGraphRunner", step: dict[str, Any], config: DynamicConfig, parent_run_id: str,
    on_answered: Callable[[str], Awaitable[None]] | None = None,
):
    """Execute one job attempt as a child run through execute_agent_step."""

    async def run_job(job: Job, attempt: JobAttempt, payload: dict[str, Any], started) -> JobOutcome:
        from langgraph.errors import GraphInterrupt

        from app.core.config import get_settings
        from app.domain.models.graph_run import GraphRun
        from app.services.agent_cleanup import cleanup_run_agents
        from app.steps.agent_executor import AgentNeedsInput, MetaLLMRejectionError, execute_agent_step
        from app.steps.agent_outcome import AgentStepFailed

        settings = get_settings()
        repo = runner._current_run_repository
        child_id = str(uuid.uuid4())
        child = GraphRun(
            id=child_id,
            graph_id=runner.id,
            kind="job",
            parent_run_id=parent_run_id,
            user_request=f"[{job.id} #{attempt.n}] {job.title or job.prompt[:200]}",
            status="running",
            current_step=job.id,
            step_statuses={job.id: "running"},
            step_inputs={job.id: payload},
            state={"request": payload.get("task", "")},
        )
        if repo is not None:
            await repo.create(child)
        await started(child_id)

        fields = OUTPUT_FIELDS[job.category]
        agent_step: dict[str, Any] = {
            "id": job.id,
            "type": "langgraph-agent",
            "agent_id": job.agent_id,
            "input_mapping": {k: k for k in payload if k != "clarification_context"},
            "output_mapping": {f: f for f in fields},
            # Only these must be there; `delegate`, `artifacts`, … are optional.
            "success_criteria": {"required": list(REQUIRED_FIELDS[job.category])},
            # Questions come back as the attempt's result: the meta-agent decides.
            "questions_mode": "return",
        }
        if config.github_repositories:
            # Scopes the job's GitHub App tokens and git credentials.
            agent_step["github_repositories"] = list(config.github_repositories)
        entry = config.pool_entry(job.agent_id)
        if entry is not None:
            # This workflow's runtime and addons for the agent (agent_usage).
            if entry.runtime:
                agent_step["runtime"] = entry.runtime
            if entry.addons:
                agent_step["addons"] = entry.addons
        # MCP access limits: the step's, then the pool entry's (each can only narrow).
        layers = [
            {k: (v.model_dump(mode="json") if v is not None else None) for k, v in m.items()}
            for m in (config.mcp_access, entry.mcp_access if entry is not None else {})
            if m
        ]
        if layers:
            agent_step["_mcp_access_layers"] = layers
        # Only sources enabled for the step reach the grant, whatever the job lists.
        grants = {
            d.source_id: list(d.operations)
            for sid in job.datasources
            if (d := config.datasource(sid)) is not None and d.operations
        }
        if config.shared_volume is not None:
            # Every job of the run mounts the same claim.
            agent_step["pvc_mount_point"] = config.shared_volume.mount_point
            agent_step["pvc_name"] = f"pvc-{parent_run_id[:12]}"
            agent_step["pvc_ttl"] = config.shared_volume.ttl
        job_state = dict(payload)
        if payload.get("clarification_context"):
            job_state["_clarification_answers"] = payload["clarification_context"]
        resume = await _previous_quota_checkpoint(repo, job, attempt)
        if resume is not None:
            # The previous attempt stopped on the usage limit: this one goes on
            # in its session, directory and workspace archive.
            job_state["_resume_checkpoint"] = resume

        outcome: JobOutcome
        result: dict[str, Any] = {}
        # Everything the failure said (the agent's own words included), for
        # recognising a usage limit.
        failure_text = ""
        classified: UsageLimitError | None = None
        answered_token = runtime_answered.set(
            once(lambda: on_answered(job.agent_id)) if on_answered is not None else None,  # type: ignore[misc]
        )
        try:
            result = await execute_agent_step(
                agent_step,
                job_state,
                _agents_for(runner),
                child_id,
                runner._callback_base_url or "",
                settings=settings,
                run_repository=repo,
                pvc_lease_repository=runner._pvc_lease_repository,
                agent_task_repository=runner._agent_task_repository,
                warm_pod_repository=runner._warm_pod_repository,
                use_meta_llm=runner._use_meta_llm,
                datasource_grants=grants or None,
                # Jobs run inside the parent workflow: its ceiling applies.
                workflow_id=runner.id,
                workflow_brain_access=getattr(runner, "_brain_access", "none"),
                workflow_brain_write_prefixes=getattr(runner, "_brain_write_prefixes", None),
                workflow_team_id=getattr(runner, "team_id", None),
            )
            output = {k: result[k] for k in fields if k in result}
            if "_meta_llm_result" in result:
                output["_meta_llm_result"] = result["_meta_llm_result"]
            outcome = JobOutcome(status="finished", output=output)
        except AgentNeedsInput as exc:
            outcome = JobOutcome(status="needs_input", questions=exc.questions)
        except GraphInterrupt as exc:
            outcome = JobOutcome(status="needs_input", questions=_questions_from_interrupt(exc))
        except MetaLLMRejectionError as exc:
            failure_text = limit_text(exc)
            outcome = JobOutcome(status="failed", error=f"quality gate rejected the output: {exc.reason}", output=exc.mapped_result or None)
        except AgentStepFailed as exc:
            failure_text = limit_text(exc)
            outcome = JobOutcome(
                status="failed", error=exc.reason, output=exc.mapped_result or None, needs_human=exc.needs_human,
            )
        except asyncio.CancelledError:
            runtime_answered.reset(answered_token)
            outcome = JobOutcome(status="failed", error="cancelled")
            await asyncio.shield(_close_child(repo, child, outcome, result, settings, cleanup_run_agents, runner))
            raise
        except UsageLimitError as exc:
            # Classified where it was read (the ACP adapter's signal).
            classified = exc
            outcome = JobOutcome(status="failed", error=str(exc), usage_limit=exc.limit.to_dict())
        except Exception as exc:
            failure_text = limit_text(exc)
            if classify_usage_limit(failure_text) is None:
                logger.warning("dynamic job %s attempt %d failed: %s", job.id, attempt.n, exc)
            outcome = JobOutcome(status="failed", error=str(exc))
        runtime_answered.reset(answered_token)
        if outcome.error != "cancelled" and await _closed_elsewhere(repo, child_id):
            # Closed from outside while the agent worked (taken over, terminated):
            # the parent has moved on, so what the agent says now is not the attempt's.
            logger.warning(
                "dynamic job %s attempt %d: run %s was closed while its agent worked; its %s outcome is dropped",
                job.id, attempt.n, child_id, outcome.status,
            )
            outcome = JobOutcome(status="failed", error="cancelled")
        if outcome.status == "failed" and outcome.error != "cancelled" and classified is None:
            outcome = await _with_usage_limit(runner, config, job, outcome, failure_text or outcome.error or "", settings)
        await asyncio.shield(_close_child(repo, child, outcome, result, settings, cleanup_run_agents, runner))
        return outcome

    return run_job


async def _with_usage_limit(
    runner: Any, config: DynamicConfig, job: Job, outcome: JobOutcome, text: str, settings: Any,
) -> JobOutcome:
    """*outcome* with its usage limit classified in the agent's time zone (and its runner told)."""
    if classify_usage_limit(text) is None:
        return outcome
    from app.domain.models.agent_usage import apply_usage

    info = None
    try:
        agent_def = await _agents_for(runner).get(job.agent_id)
        if agent_def is not None:
            entry = config.pool_entry(job.agent_id)
            info = await runtime_info(apply_usage(agent_def, entry.runtime if entry else None, None))
    except Exception:
        logger.debug("dynamic job %s: resolving the agent's runtime failed", job.id, exc_info=True)
    limit = classify_usage_limit(text, tz=info.tz if info else None, policy=UsageLimitPolicy.from_settings(settings))
    if limit is None:
        return outcome
    if info is not None:
        await mark_runner_limited(info, limit)
    logger.info("dynamic job %s (agent %s): usage limit, can resume at %s", job.id, job.agent_id, limit.resume_at.isoformat())
    return outcome.model_copy(update={"usage_limit": limit.to_dict()})


async def _previous_quota_checkpoint(repo: Any, job: Job, attempt: JobAttempt) -> dict[str, Any] | None:
    """The quota checkpoint *attempt* goes on from: the latest earlier attempt's that stopped on a usage limit.

    Attempts lost to a backend restart in between (cancelled, followed by a
    ``restart`` attempt) are skipped: a resumed attempt that was lost worked in
    the same session and directory.
    Any other outcome in between (finished, failed for another reason) ends
    the chain: the job then starts afresh, as before.
    """
    if repo is None:
        return None
    from app.steps.acp_executor import quota_checkpoint_key

    following = attempt
    for previous in sorted((a for a in job.attempts if a.n < attempt.n), key=lambda a: a.n, reverse=True):
        if previous.status == "cancelled" and not previous.usage_limit and following.reason == "restart":
            following = previous
            continue
        if not previous.usage_limit or not previous.child_run_id:
            return None
        try:
            child = await repo.get(previous.child_run_id)
        except Exception:  # noqa: BLE001 — without it the attempt starts afresh, as before
            logger.warning("dynamic job %s: could not read attempt %d's run", job.id, previous.n, exc_info=True)
            return None
        found = ((child.state or {}) if child is not None else {}).get(quota_checkpoint_key(job.id))
        return found if isinstance(found, dict) else None
    return None


async def _closed_elsewhere(repo: Any, child_id: str) -> bool:
    """Whether the job run *child_id* was cancelled by someone other than its executor."""
    if repo is None:
        return False
    try:
        fresh = await repo.get(child_id)
    except Exception:
        logger.debug("dynamic job run %s: could not re-read its status", child_id, exc_info=True)
        return False
    return fresh is not None and fresh.status == "cancelled"


async def _close_child(repo, child, outcome: JobOutcome, result: dict, settings, cleanup_run_agents, runner) -> None:
    try:
        # Agents are per attempt: nothing reuses a job's pod.
        # Remove the runner workspace when the job attempt finished or was
        # cancelled (both are final — the attempt will never be resumed).
        # Failed attempts may be retried by the parent's re-dispatch, so their
        # workspace is preserved; needs_input is still active (waiting_approval).
        _is_cancelled = outcome.error == "cancelled"
        _repo_for_ws = repo if outcome.status == "finished" or _is_cancelled else None
        await cleanup_run_agents(
            child.id, settings, warm_pod_repository=runner._warm_pod_repository, run_repository=_repo_for_ws,
        )
    except Exception:
        logger.debug("cleanup for job run %s failed", child.id, exc_info=True)
    if repo is None:
        return
    try:
        fresh = await repo.get(child.id) or child
        status = {"finished": "completed", "failed": "failed", "needs_input": "waiting_approval"}[outcome.status]
        if outcome.error == "cancelled":
            status = "cancelled"
        fresh.status = status  # type: ignore[assignment]
        fresh.step_statuses = {**fresh.step_statuses, child.current_step: {"completed": "finished", "waiting_approval": "waiting_clarification"}.get(status, status)}
        fresh.step_outputs = {**fresh.step_outputs, child.current_step: result or outcome.output or {}}
        if outcome.error:
            fresh.state = {**(fresh.state or {}), "error": outcome.error}
        fresh.touch()
        await repo.update(fresh)
    except Exception:
        logger.exception("failed to close job run %s", child.id)


async def _let_go_quota(quota: DynamicQuota | None, step_id: str) -> None:
    if quota is None:
        return
    try:
        await quota.finish()
    except Exception:
        logger.warning("dynamic step '%s': releasing its quota queue places failed", step_id, exc_info=True)


def _quota_llm_call(call: Any, quota: DynamicQuota, key: str) -> Any:
    """The meta-LLM call through its account's quota queue (*key* = ``llm:<provider>``).

    Before the call: fail or park when the account is locked or runs wait for
    it. A call that fails on the account's limit or credits locks it and does
    the same; the parked run asks again when the queue resumes it.
    """
    queue = quota.queue

    async def guarded(system: str, user: str) -> tuple[str, dict[str, int] | None]:
        await queue.admit(
            run_id=quota.run_id, key=key, step_id=quota.step_id, fail_on_quota=quota.fail_on_quota, since=quota.since,
        )
        try:
            answer = await call(system, user)
        except Exception as exc:
            limit = classify_error(exc)
            if limit is None:
                # Failed for another reason: not proof the quota is back.
                await queue.done(run_id=quota.run_id, key=key, answered=False)
                raise
            logger.info("dynamic step '%s': meta-LLM account %s out of quota: %s", quota.step_id, key, limit.message)
            if not quota.fail_on_quota and quota.since is None:
                quota.since = clock().now()
            await queue.hit(
                run_id=quota.run_id, key=key, step_id=quota.step_id, limit=limit, fail_on_quota=quota.fail_on_quota,
                since=quota.since,
            )
        await queue.done(run_id=quota.run_id, key=key)
        return answer

    return guarded


def make_dynamic_node(runner: "YamlGraphRunner", step: dict[str, Any]):
    step_id = step["id"]
    out_key = output_key(step)

    async def node(state: dict) -> dict:
        from langgraph.errors import GraphBubbleUp

        config = DynamicConfig.from_step(step)
        run = runner._current_run
        repo = runner._current_run_repository
        run_id = run.id if run is not None else "unknown"
        store = _RunStore(run, repo, step_id)

        if runner._agent_backend is None:
            return {"__failed_step__": step_id, "error": "agent backend not configured"}
        agents: dict[str, Any] = {}
        from app.domain.models.agent_usage import apply_usage
        for entry in config.agent_pool:
            agent_def = await _agents_for(runner).get(entry.agent_id)
            if agent_def is None:
                return {"__failed_step__": step_id, "error": f"dynamic step '{step_id}': agent '{entry.agent_id}' in the pool does not exist"}
            # The roster shows the agent as this workflow uses it.
            agents[entry.agent_id] = apply_usage(agent_def, entry.runtime, entry.addons)
        fallback = await _offer_default_agent(runner, config)
        if fallback is not None:
            agents[fallback[0]] = fallback[1]

        template = step.get("request_template")
        request = runner._render(template, state) if template else str(state.get("request") or "")

        from app.core.config import get_settings
        from app.services.agent_inbox import deliver_answer

        async def stopped() -> bool:
            if repo is None or run is None:
                return False
            try:
                fresh = await repo.get(run.id)
            except Exception:
                return False
            return fresh is not None and fresh.status in ("failed", "cancelled")

        async def deliver(child_run_id: str, text: str) -> None:
            await deliver_answer(repo, child_run_id, text)

        # The hub outlives this node across a gate: attempts started before the
        # pause keep running and are found again on resume.
        settings = get_settings()
        runtime_keys = {aid: key for aid, a in agents.items() if (key := runtime_key(a))}
        store.runtime_keys = runtime_keys
        quota: DynamicQuota | None = None
        llm_call = build_llm_call(config, settings)
        if run is not None:
            from app.application.quota_queue import get_quota_queue

            pause = getattr(run, "pause", None)
            quota = DynamicQuota(
                get_quota_queue(), run_id, step_id, runner.fail_on_quota,
                since=pause.since if pause is not None and pause.step_id == step_id else None,
            )
            llm_call = _quota_llm_call(
                llm_call, quota, llm_quota_key(config.dispatcher_provider or settings.meta_llm_provider or settings.llm_provider),
            )

        hub = hub_for(run_id, step_id)
        hub.configure(
            job_runner=make_job_runner(
                runner, step, config, run_id,
                # A job's agent waiting for a human: its runtime answered.
                on_answered=(lambda agent_id: quota.queue.done(run_id=run_id, key=store.key_of(agent_id)))
                if quota is not None else None,
            ),
            on_attempt=store.record_attempt,
            recorded=store.recorded,
            deliver_answer=deliver,
        )
        graph = build_job_graph(
            config=config,
            meta=LlmMetaAgent(llm_call),
            roster=build_roster(config, agents),
            request=request,
            run_id=run_id,
            hub=hub,
            persist=store.save,
            stop_check=stopped,
            # Agents sharing a runner agent or a pool share its usage limit.
            runtime_keys=runtime_keys,
            limit_policy=UsageLimitPolicy.from_settings(settings),
            quota=quota,
            agent_ids=list(agents),
        )
        # A fresh pass starts from the mirrored DAG (empty, or kept by a manual
        # retry); a resumed pass ignores the input and continues from the
        # subgraph's own checkpoint.
        from app.application.concurrency import queue_since

        # Released by the quota queue: its jobs take their places in the
        # runtimes' concurrency queues by when the run first waited.
        since_token = queue_since.set(quota.since if quota is not None else None)
        try:
            final = await graph.ainvoke(initial_input(store.load()), {"recursion_limit": RECURSION_LIMIT})
        except GraphBubbleUp:
            raise  # paused at a gate: the hub keeps the running attempts
        except QuotaParked:
            drop_hub(run_id, step_id)
            raise  # parked: it keeps its places in the quota queues
        except Exception:
            drop_hub(run_id, step_id)
            await _let_go_quota(quota, step_id)
            raise
        except BaseException:
            drop_hub(run_id, step_id)
            raise
        finally:
            queue_since.reset(since_token)
        drop_hub(run_id, step_id)
        await _let_go_quota(quota, step_id)
        dag = DynamicRunState.model_validate(final["dag"])
        result = result_of(dag)
        update: dict[str, Any] = {out_key: result, **lifted_outputs(step, result)}
        approvals = final.get("approvals") or []
        if approvals:
            update["approval_history"] = [*(state.get("approval_history") or []), *approvals]
        if dag.status == "failed":
            update["__failed_step__"] = step_id
            update["error"] = dag.error
        return update

    return node


def validate_dynamic_steps(steps: Any) -> list[str]:
    """Problems with every ``type: dynamic`` step's config (empty = fine)."""
    from pydantic import ValidationError

    errors: list[str] = []
    if not isinstance(steps, list):
        return errors
    for step in steps:
        if not isinstance(step, dict) or step.get("type") != "dynamic":
            continue
        sid = step.get("id", "?")
        try:
            config = DynamicConfig.from_step(step)
        except ValidationError as exc:
            for err in exc.errors():
                loc = ".".join(str(p) for p in err.get("loc", ()))
                errors.append(f"step '{sid}': {loc + ': ' if loc else ''}{err.get('msg')}")
            continue
        if config.default_agent:
            # The built-in agent joins the pool at run time and fills any category.
            from app.application.default_agent import DEFAULT_AGENT_ID
            from app.domain.models.dynamic import PoolAgent
            if config.pool_entry(DEFAULT_AGENT_ID) is None:
                config.agent_pool.append(PoolAgent(agent_id=DEFAULT_AGENT_ID, max_instances=2))
        if not config.agent_pool:
            errors.append(
                f"step '{sid}': agent_pool is empty — select the agents this workflow may use, "
                "or allow the default agent (default_agent: true)"
            )
        for category, slot in config.jobs.items():
            can_fill = any(not a.categories or category in a.categories for a in config.agent_pool)
            if config.agent_pool and slot.min > 0 and not can_fill:
                errors.append(f"step '{sid}': no agent in the pool may fill {category} jobs (jobs.{category}.min is {slot.min})")
        if config.plan is not None and config.agent_pool:
            for problem in validate_jobs(config.plan, config, []):
                errors.append(f"step '{sid}': plan: {problem}")
    return errors


async def child_summaries(run_repository: Any, run_id: str) -> dict[str, Any]:
    """Live view of each job attempt's child run, keyed by child run id."""
    list_children = getattr(run_repository, "list_children", None)
    if list_children is None:
        return {}
    try:
        children = await list_children(run_id)
    except Exception:
        logger.debug("listing job runs of %s failed", run_id, exc_info=True)
        return {}
    out: dict[str, Any] = {}
    for child in children:
        state = child.state or {}
        job_step = child.current_step or ""
        progress = state.get(f"_agent_progress_{job_step}") or []
        out[child.id] = {
            "status": child.status,
            "job_id": job_step,
            "pending_question": state.get("_pending_question"),
            "progress": progress[-8:] if isinstance(progress, list) else [],
            "error": state.get("error"),
            "updated_at": child.updated_at.isoformat() if child.updated_at else None,
        }
    return out


async def _offer_default_agent(runner: Any, config: DynamicConfig) -> tuple[str, Any] | None:
    """Add carrier's built-in agent to *config*'s pool as the last resort.

    Only when the step allows it and the author did not list it themselves (a
    listed entry is used as written). It runs on the workflow owner's runtime
    (app.application.default_agent.owner_runtime), else inside carrier.
    """
    from app.application.default_agent import DEFAULT_AGENT_ID, owner_runtime
    from app.application.runners import get_runner_hub
    from app.domain.models.agent_usage import apply_usage
    from app.domain.models.dynamic import PoolAgent

    if not config.default_agent or config.pool_entry(DEFAULT_AGENT_ID) is not None:
        return None
    agent_def = await _agents_for(runner).get(DEFAULT_AGENT_ID)
    if agent_def is None:
        return None
    runtime = await owner_runtime(
        getattr(runner, "owner_id", None), hub=get_runner_hub(), agent_backend=runner._agent_backend,
    )
    config.agent_pool.append(PoolAgent(agent_id=DEFAULT_AGENT_ID, max_instances=2, runtime=runtime))
    logger.info(
        "dynamic step: default agent offered on %s",
        (runtime or {}).get("runner_id") or (runtime or {}).get("pool_id") or "carrier",
    )
    return DEFAULT_AGENT_ID, apply_usage(agent_def, runtime, None)


def _agents_for(runner: Any) -> Any:
    """The agent backend as this workflow sees it: agents granted to it count."""
    from app.application.visibility import granted_for_workflow
    return granted_for_workflow(runner._agent_backend, getattr(runner, "id", None))
