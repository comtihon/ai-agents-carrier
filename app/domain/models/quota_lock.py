"""A runtime out of quota and the runs waiting for it (app.application.quota_queue).

One :class:`QuotaLock` per runtime key (``agent:<id>``, ``runner:<id>:<agent>``,
``pool:<id>``, ``llm:<provider>``) while it is limited or while runs still
wait in its queue. The lock says until when the runtime is out of quota
(``locked_until``); ``queue`` holds the parked runs in arrival order (by when
each first waited, so a run that hits the limit again keeps its place).

When the quota is back the whole queue is released at once, first come first
served; how many run at a time is the runtime's concurrency limit. "Back"
means: the reset time the runtime gave has passed, the owner said so (credits
added), or a probe went through. Without a reset time the queue first lets
one run through (``active``) as that probe; once its step answered, the rest
follow.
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
    # The probe: the one run let through to find out whether the quota is back.
    active: QuotaQueueEntry | None = None
    # The quota is known to be back (a probe answered, or the owner added
    # credits): release the whole queue instead of probing.
    confirmed: bool = False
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

    def releases_all(self, now: datetime) -> bool:
        """The quota is back for sure: everyone queued may go, not just a probe."""
        return self.due(now) and (self.confirmed or self.resets_at is not None)

    def idle(self, now: datetime) -> bool:
        """Nothing left to keep: not limited, no queue, no active run."""
        return self.active is None and not self.queue and not self.limited(now)
