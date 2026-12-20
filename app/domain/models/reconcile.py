"""What the trigger reconciler (app.application.trigger_reconciler) remembers.

One :class:`ReconcileItem` per thing an event-triggered workflow works on:
a GitHub routing rule and pull request, or a ``sentry_trigger`` step and
Sentry issue. It records the last run started for it (by a real event or by
the reconciler), how many runs the reconciler started since the last reset,
and whether the reconciler gave up on it.
"""
from __future__ import annotations

from datetime import datetime, timezone
from typing import Any, Literal

from pydantic import BaseModel, Field, field_validator

Source = Literal["github", "sentry"]


def _utc(value: datetime | None) -> datetime | None:
    # MongoDB hands datetimes back naive (in UTC).
    if value is not None and value.tzinfo is None:
        return value.replace(tzinfo=timezone.utc)
    return value


class ReconcileItem(BaseModel):
    key: str
    source: Source
    workflow_id: str
    # GitHub: {repo, number, installation_id, rule}; Sentry: {issue_id, step_id, short_id}.
    target: dict[str, Any] = Field(default_factory=dict)
    # GitHub: the pull request's head SHA (a new commit resets the item); Sentry: "".
    version: str = ""
    # Runs the reconciler started since the last reset (a real event, a new
    # version or a successful run resets it).
    attempts: int = 0
    last_run_id: str | None = None
    last_started_by: Literal["event", "reconciler"] | None = None
    last_started_at: datetime | None = None
    last_error: str | None = None
    gave_up: bool = False
    gave_up_at: datetime | None = None
    updated_at: datetime | None = None

    @field_validator("last_started_at", "gave_up_at", "updated_at")
    @classmethod
    def _as_utc(cls, value: datetime | None) -> datetime | None:
        return _utc(value)


class ReconcileStatus(BaseModel):
    """One source's last reconcile pass."""

    source: Source
    last_reconcile_at: datetime | None = None
    last_duration_ms: int | None = None
    last_candidates: int = 0
    last_started: list[str] = Field(default_factory=list)   # run ids started by the last pass
    last_skipped: dict[str, int] = Field(default_factory=dict)  # reason -> count
    last_error: str | None = None
    total_started: int = 0
    total_given_up: int = 0

    @field_validator("last_reconcile_at")
    @classmethod
    def _as_utc(cls, value: datetime | None) -> datetime | None:
        return _utc(value)
