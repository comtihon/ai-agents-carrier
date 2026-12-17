"""Instance generations: which carrier process is the one that serves.

Carrier holds runner sockets and in-process runs in memory, so exactly one
process may serve at a time. Each process that starts claims the next
*generation*; a process that sees a generation newer than its own hands over
(``app.application.instance_takeover``).
"""

from __future__ import annotations

from datetime import datetime

from pydantic import BaseModel, Field


class InstanceIdentity(BaseModel):
    """One carrier process."""

    instance_id: str
    # Cloud Run revision (``K_REVISION``), empty elsewhere.
    revision: str = ""
    host: str = ""
    started_at: datetime


class LiveGeneration(BaseModel):
    """A generation whose process has not handed over yet (or died without doing so)."""

    generation: int
    instance_id: str
    revision: str = ""
    heartbeat_at: datetime


class GenerationState(BaseModel):
    """The single generation document."""

    generation: int = 0
    holder: InstanceIdentity | None = None
    # Generations that claimed and have not acknowledged a hand-over yet.
    live: list[LiveGeneration] = Field(default_factory=list)
    # When the last claims happened, oldest first (bounded): the churn breaker
    # counts how often the generation advanced recently.
    claims: list[datetime] = Field(default_factory=list)


class ClaimResult(BaseModel):
    """What a claim got: its generation, and the state just before it."""

    generation: int
    previous: GenerationState
