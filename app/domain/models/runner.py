"""Runners: machines that dial carrier with acp-web-proxy and offer their ACP agents.

A runner is enrolled by number matching (see app.application.runners): the
machine shows a number, a signed-in user types it into carrier's UI and
approves. The approver owns the runner; its agents become ``AgentDefinition``s
with ``default_runtime: "runner"``.
"""

from __future__ import annotations

from datetime import datetime
from typing import Literal

from pydantic import BaseModel, Field

from app.domain.models.definition_repo import ItemSource
from app.domain.models.ownership import OwnedResource


class AgentLimit(BaseModel):
    """An agent on a runner that ran out of quota, until ``until`` (None: unknown)."""

    until: datetime | None = None
    kind: str = "usage_limit"
    message: str = ""
    updated_at: datetime | None = None


class ProxyRef(BaseModel):
    """A release of acp-web-proxy: its tag, pinned to the commit the tag names."""

    ref: str
    sha: str
    set_by: str | None = None
    set_at: datetime | None = None


class RunnerUpdateSettings(BaseModel):
    """What the machine allows (its own config.yaml; carrier cannot change it)."""

    mode: str = "carrier"
    source: str = ""
    # Started by acp-web-proxy's supervisor, which is what applies an update.
    supervised: bool = False


class RunnerUpdateStatus(BaseModel):
    """Last known state of an update carrier asked a runner for."""

    # requested | accepted | waiting | installing | restarting | done | failed
    # | refused | unsupported
    state: str
    ref: str | None = None
    sha: str | None = None
    error: str | None = None
    updated_at: datetime | None = None
    # The commit the runner ran when carrier asked.
    from_commit: str | None = None


class Runner(OwnedResource):
    id: str
    name: str = ""
    hostname: str = ""
    os: str = ""
    arch: str = ""
    tz: str | None = None
    version: str = ""
    # Full git commit of the acp-web-proxy build, when it reports one (0.5.0+).
    commit: str = ""
    agents: list[str] = Field(default_factory=list)
    default_agent: str | None = None
    labels: dict[str, str] = Field(default_factory=dict)
    # acp-web-proxy release this runner should run; None: the global default
    # (app.application.runner_updates).
    desired_proxy: ProxyRef | None = None
    # Follow the global default release, which carrier's release watcher moves
    # to each new acp-web-proxy release (app.application.proxy_releases). Off:
    # the runner stays where it is unless it is given a release of its own.
    proxy_auto_update: bool = True
    updates: RunnerUpdateSettings | None = None
    update_status: RunnerUpdateStatus | None = None
    # sha256 of the runner credential's secret; never returned by the API.
    secret_hash: str = ""
    # Public P-256 JWK the machine signs broker requests with
    # (app.infrastructure.auth.agent_identity), and its RFC 7638 thumbprint.
    device_key: dict[str, str] | None = None
    device_key_thumbprint: str | None = None
    approved_by: str | None = None
    approved_by_name: str | None = None
    created_at: datetime | None = None
    last_seen: datetime | None = None
    connected_at: datetime | None = None
    # Agents (by name on the machine) that hit a usage limit.
    limits: dict[str, AgentLimit] = Field(default_factory=dict)
    # Most runs of each agent (by name on the machine) at once, across every
    # workflow and user; more runs queue (app.application.concurrency).
    agent_concurrency: dict[str, int] = Field(default_factory=dict)
    # Pre-authorised by a definition repository (docs/definition-repos.md);
    # set by the sync and by automatic approval only.
    source: ItemSource | None = None


EnrollmentStatus = Literal["pending", "approved", "denied", "consumed"]


class RunnerEnrollment(BaseModel):
    """A machine asking to become a runner, until approved, denied or expired."""

    id: str
    code_hash: str
    poll_token_hash: str
    status: EnrollmentStatus = "pending"
    hostname: str = ""
    os: str = ""
    arch: str = ""
    tz: str | None = None
    version: str = ""
    agents: list[str] = Field(default_factory=list)
    default_agent: str | None = None
    request_ip: str | None = None
    device_key: dict[str, str] | None = None
    created_at: datetime
    expires_at: datetime
    # Set on approval: the runner the poll hands out a credential for.
    runner_id: str | None = None
    decided_by: str | None = None
    decided_by_name: str | None = None
