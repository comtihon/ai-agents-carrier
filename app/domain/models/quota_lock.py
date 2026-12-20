"""A runtime out of quota and the runs waiting for it (app.application.quota_queue).

One :class:`QuotaLock` per runtime key (``agent:<id>``, ``runner:<id>:<agent>``,
``pool:<id>``, ``llm:<provider>``) while it is limited or while runs still
wait in its queue. The lock says until when the runtime is out of quota
(``locked_until``); ``queue`` holds the parked runs in arrival order;
``active`` is the one run the queue let through, whose step on the runtime is
in progress. The next queued run goes only once that step is over.
"""
from __future__ import annotations

from datetime import datetime, timezone

from pydantic import BaseModel, Field, field_validator


def _utc(value: datetime | None) -> datetime | None:
    # MongoDB hands datetimes back naive (in UTC).
    if value is not None and value.tzinfo is None:
        return value.replace(tzinfo=timezone.utc)
    return value


class QuotaQueueEntry(BaseModel):
    run_id: str
    step_id: str
    enqueued_at: datetime

    @field_validator("enqueued_at")
    @classmethod
    def _as_utc(cls, value: datetime) -> datetime:
        return _utc(value) or value


class QuotaLock(BaseModel):
    key: str
    # Until when the runtime is out of quota (the reset plus a margin, or the
    # next retry). None: not limited any more, the queue drains.
    locked_until: datetime | None = None
    # usage_limit | rate_limited | credits_exhausted
    kind: str = "usage_limit"
    message: str = ""
    # When the runtime said it resets (None: it did not say).
    resets_at: datetime | None = None
    # When the runtime was first found out of quota.
    since: datetime | None = None
    # How often a resumed run hit the limit again.
    probes: int = 0
    active: QuotaQueueEntry | None = None
    queue: list[QuotaQueueEntry] = Field(default_factory=list)
    updated_at: datetime | None = None

    @field_validator("locked_until", "resets_at", "since", "updated_at")
    @classmethod
    def _as_utc(cls, value: datetime | None) -> datetime | None:
        return _utc(value)

    def limited(self, now: datetime) -> bool:
        return self.locked_until is not None and self.locked_until > now

    def admits(self, run_id: str, now: datetime) -> bool:
        """May *run_id* use the runtime now, without queueing?

        The active run may. Anyone else only when the runtime is not limited
        and nobody waits or works ahead of it.
        """
        if self.active is not None:
            return self.active.run_id == run_id
        return not self.queue and not self.limited(now)

    def due(self, now: datetime) -> bool:
        """The queue's head may be resumed now."""
        return self.active is None and bool(self.queue) and not self.limited(now)

    def idle(self, now: datetime) -> bool:
        """Nothing left to keep: not limited, no queue, no active run."""
        return self.active is None and not self.queue and not self.limited(now)
