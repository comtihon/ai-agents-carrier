from __future__ import annotations

from datetime import datetime, timezone
from typing import Any, Literal

from pydantic import BaseModel, Field, field_validator


class RoutingEvent(BaseModel):
    """Single routing or node-start event persisted for restart resilience."""
    ts: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
    event: Literal["route", "node_start"]
    node: str            # source node for "route", executing node for "node_start"
    target: str = ""     # destination for "route" events
    condition: str = ""  # matched when-condition (empty = default route)
    iteration: int = 0   # _visit_counts for the source node at decision time


class WaitingTransition(BaseModel):
    """Active inter-node `wait_seconds` delay (set while the router sleeps)."""
    source: str
    target: str
    wait_seconds: float
    started_at: datetime


class RunPause(BaseModel):
    """A step (or dynamic jobs) of a run waits for a runtime's quota.

    Set while the run is ``waiting_quota``: parked in the runtime's queue
    (``app.application.quota_queue``), with no process holding it. When the
    queue resumes the run, the step runs again with a note that it was resumed;
    the pause is cleared once the step got past the limit.
    """

    reason: Literal["usage_limit"] = "usage_limit"
    step_id: str
    # The runtime whose queue the run waits in (agent:<id>, runner:<id>:<agent>,
    # pool:<id>, llm:<provider>).
    key: str | None = None
    # Dynamic steps: the jobs waiting (empty for a static agent step).
    job_ids: list[str] = Field(default_factory=list)
    agent_id: str | None = None
    message: str = ""
    # When the runtime said it resets (None: it did not say; resume_at is the retry interval).
    resets_at: datetime | None = None
    # When the runtime is tried again (the lock's, as last known to this run).
    resume_at: datetime
    # When the limit was first hit.
    since: datetime
    # How often the run was parked on this step.
    waits: int = 0

    @field_validator("resets_at", "resume_at", "since")
    @classmethod
    def _utc(cls, value: datetime | None) -> datetime | None:
        # MongoDB hands datetimes back naive (in UTC): compare them as UTC.
        if value is not None and value.tzinfo is None:
            return value.replace(tzinfo=timezone.utc)
        return value


class RunnerWorkspace(BaseModel):
    """Record of a directory on a connected machine (acp-web-proxy runner) used by one step.

    Stored as a top-level array on the run document and managed exclusively
    via ``MongoGraphRunRepository.add_runner_workspace`` /
    ``remove_runner_workspaces`` ($push / $pull) so it is never clobbered by
    full-document ``update()`` writes.
    """

    step_id: str
    runner_id: str
    dir: str
    recorded_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))


class GraphRun(BaseModel):
    id: str                          # == LangGraph thread_id
    graph_id: str
    user_request: str = ""
    status: Literal[
        "running", "waiting_approval", "waiting_agent", "waiting_quota", "completed", "failed", "cancelled", "rejected"
    ]
    parent_run_id: str | None = None  # set when this run was spawned by a workflow step
    # "job": one attempt of a dynamic-workflow job, executed under its own run id
    # so parallel instances of one agent never share a container/pod identity.
    # Hidden from the run list; reached through the parent's dynamic DAG.
    kind: Literal["workflow", "job"] = "workflow"
    agent_url: str | None = None  # URL of the running agent HTTP server (set while waiting_agent)
    # Snapshot of the workflow definition at the time the run was started.
    # Stored so that approval-resume uses the exact same definition even after
    # the workflow is updated or the registry is refreshed.
    workflow_definition: dict[str, Any] | None = None
    state: dict[str, Any] = {}       # latest graph state snapshot
    # Runner workspace records — managed by add_runner_workspace / remove_runner_workspaces;
    # update() NEVER writes this field (see MongoGraphRunRepository._to_doc).
    runner_workspaces: list[RunnerWorkspace] = Field(default_factory=list)
    current_step: str | None = None  # id of the node currently active / paused
    step_statuses: dict[str, str] = {}   # step_id → pending/running/finished/skipped/failed/waiting_clarification/waiting_approval/waiting_quota
    step_inputs: dict[str, Any] = {}    # step_id → state snapshot passed into the node
    step_outputs: dict[str, Any] = {}   # step_id → raw node output dict (captured during streaming)
    waiting_transition: WaitingTransition | None = None
    # Set while a step waits out a usage limit (see RunPause); None otherwise.
    pause: RunPause | None = None
    # Routing + node-start journal — used to recover from backend restarts mid-run.
    # Appended on every routing decision and every node execution start so that on
    # resume we know the exact position in the graph and can clear stale sentinels
    # (e.g. __failed_step__ left over from a previous loop iteration).
    routing_log: list[RoutingEvent] = Field(default_factory=list)
    # Dynamic steps' run-time records (step_id → DynamicRunState dump): the
    # agent DAG the dispatcher built, every job attempt, every decision.
    dynamic: dict[str, Any] = Field(default_factory=dict)
    # LangSmith / local tracing
    langsmith_run_id: str | None = None
    trace_data: dict[str, Any] = Field(default_factory=dict)
    # Crash-loop guard. Startup recovery increments this in Mongo (atomic $inc)
    # *before* resuming the run, and stream_graph_to_pause zeroes it whenever a
    # step completes and is persisted. A value that keeps climbing therefore
    # means "resumed N times on startup and the server died each time before
    # the run made any progress" — see ApplicationContainer._recover_incomplete_runs.
    recovery_attempts: int = 0
    # "<topic>/<message id>" of the Pub/Sub message that started this run.
    # Unique per workflow (Mongo index), so a redelivered message cannot
    # start the same run twice.
    trigger_message_id: str | None = None
    # Permanent dedup key for check_run-triggered workflows that use
    # ``dedupe: pr_head``.  Format: ``{repo}:{pr_number}:{sha}``.
    # Unique per workflow (Mongo index), so only one run can exist for a
    # given (repo, PR, head SHA) combination regardless of how many
    # check_run events complete for that commit.
    pr_head_dedup_key: str | None = None
    last_recovery_at: datetime | None = None
    # Distributed run ownership (app.application.run_ownership). The replica
    # executing the run holds a lease on it: owner_id names that process,
    # lease_expires_at is pushed forward by its heartbeat. epoch goes up on
    # every change of hands (claim, takeover, terminate) and is the fencing
    # token: run writes match the owner_id/epoch the writer loaded, so a
    # replica that lost the run cannot write over its new owner. A paused or
    # finished run has no owner. Only ownership operations change these four
    # fields; a full-run write leaves them as they are in Mongo.
    owner_id: str | None = None
    epoch: int = 0
    lease_expires_at: datetime | None = None
    heartbeat_at: datetime | None = None
    created_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
    updated_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))

    def touch(self) -> None:
        self.updated_at = datetime.now(timezone.utc)


def run_outcome(run: GraphRun) -> str | None:
    """How a finished run went, beyond its status.

    ``succeeded``: completed with no failed step. ``completed_with_errors``:
    the run went to its end, but at least one step failed and was carried
    past (``ignore_errors``). ``failed`` / ``cancelled`` / ``rejected``: as the
    status says. ``None`` while the run is not finished.
    """
    if run.status == "completed":
        failed = [sid for sid, st in (run.step_statuses or {}).items() if st == "failed"]
        return "completed_with_errors" if failed else "succeeded"
    if run.status in ("failed", "cancelled", "rejected"):
        return run.status
    return None
