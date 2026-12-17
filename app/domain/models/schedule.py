"""Distributed schedules: cron workflow triggers and claimed periodic ticks.

One document per schedule in the ``schedules`` collection. Every carrier
replica polls for due schedules; a fire is claimed with a compare-and-set on
``next_fire_at``, so it runs on exactly one replica
(app.application.schedules).
"""

from __future__ import annotations

import hashlib
import json
from datetime import datetime, timezone
from typing import Any, Literal

from pydantic import BaseModel, Field

MisfirePolicy = Literal["skip", "catch_up_once"]


class ScheduleSpec(BaseModel):
    """What a schedule is: written by whoever defines it (a workflow step, the system)."""

    id: str
    kind: Literal["cron", "interval"]
    # Name of the handler that fires it (ScheduleService.register_handler).
    # A replica only claims schedules whose handler it knows, so a rolling
    # deploy never hands a fire to a replica that cannot run it.
    handler: str
    cron: str | None = None
    timezone: str = "UTC"
    interval_s: float | None = None
    # "workflow": derived from a workflow step, removed with it. "system":
    # carrier's own periodic jobs.
    source: Literal["workflow", "system"] = "workflow"
    workflow_id: str | None = None
    step_id: str | None = None
    payload: dict[str, Any] = Field(default_factory=dict)
    enabled: bool = True
    # A fire found later than misfire_grace_s after its time: "skip" drops it,
    # "catch_up_once" runs it once. Several missed fires always collapse into
    # the latest one.
    misfire: MisfirePolicy = "skip"
    misfire_grace_s: float = 300.0
    # Handler-defined cap on work this schedule may have in flight (cron
    # workflows: incomplete runs it started). 0: no cap.
    max_pending: int = 1

    def timing_hash(self) -> str:
        """Changes when the times it fires at change (not payload or policy)."""
        raw = json.dumps([self.kind, self.cron, self.timezone, self.interval_s], sort_keys=True)
        return hashlib.sha256(raw.encode()).hexdigest()[:16]


class ScheduleClaim(BaseModel):
    """A fire being run: which replica, until when its claim holds."""

    fire_at: datetime
    owner_id: str
    until: datetime
    attempt: int = 1


class Schedule(ScheduleSpec):
    """A stored schedule: its spec plus the state of its fires."""

    timing_hash_: str = Field(default="", alias="timing_hash")
    next_fire_at: datetime | None = None
    inflight: ScheduleClaim | None = None
    # Handler-owned state kept between fires (an event poller's cursor).
    state: dict[str, Any] = Field(default_factory=dict)
    last_fire_at: datetime | None = None
    last_fired_by: str | None = None
    last_result: str | None = None
    last_error: str | None = None
    created_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))
    updated_at: datetime = Field(default_factory=lambda: datetime.now(timezone.utc))

    model_config = {"populate_by_name": True}
