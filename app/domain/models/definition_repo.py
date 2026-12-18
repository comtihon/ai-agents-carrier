"""Definition repositories: git repositories carrier syncs definitions from.

See docs/definition-repos.md. A repository is configured by a super admin; the
agents, workflows, runtime pools and runners in it become carrier items with
the repository's visibility, stamped with an :class:`ItemSource`.
"""

from __future__ import annotations

import re
from datetime import datetime
from typing import Any, Literal

from pydantic import BaseModel, Field, field_validator

RepoMode = Literal["read_only", "read_write"]
RepoVisibility = Literal["public", "team", "private"]
AuthKind = Literal["none", "token", "ssh"]
ItemKind = Literal["agent", "workflow", "pool", "runner"]
SyncState = Literal["never", "ok", "error", "syncing"]

REPO_ID_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,38}[a-z0-9])?$")
MIN_POLL_S = 60
MAX_POLL_S = 86400


class ItemSource(BaseModel):
    """Where a carrier item came from. Set by the sync only, never by a client."""

    repo_id: str
    repo_name: str = ""
    # File path relative to the repository root.
    path: str
    # Commit the item was last synced from (or written back as).
    commit: str = ""
    mode: RepoMode = "read_only"
    # git blob id of the file at ``commit``: a write-back checks the file is
    # still this version before it overwrites it.
    blob: str = ""


class RepoAuth(BaseModel):
    """How carrier authenticates to the git host. Secrets are stored protected
    (``{secret_enc}`` / ``{secret_ref}`` / ``{from_config}``), never plain."""

    kind: AuthKind = "none"
    username: str | None = None
    token: dict[str, Any] | None = None
    private_key: dict[str, Any] | None = None
    known_hosts: str | None = None


class RepoProblem(BaseModel):
    path: str
    error: str


class RepoStatus(BaseModel):
    state: SyncState = "never"
    commit: str | None = None
    synced_at: datetime | None = None
    error: str | None = None
    counts: dict[str, int] = Field(default_factory=dict)
    problems: list[RepoProblem] = Field(default_factory=list)


class RunnerKey(BaseModel):
    """A machine a trusted repository pre-authorises, by its device key."""

    name: str
    thumbprint: str
    runner_id: str
    path: str
    blob: str = ""
    labels: dict[str, str] = Field(default_factory=dict)
    agent_concurrency: dict[str, int] = Field(default_factory=dict)


class DefinitionRepo(BaseModel):
    id: str
    name: str = ""
    url: str
    ref: str = "main"
    path: str = ""
    mode: RepoMode = "read_only"
    visibility: RepoVisibility = "public"
    team_id: str | None = None
    owner_id: str | None = None
    owner_name: str | None = None
    trusted: bool = False
    prune: bool = True
    enabled: bool = True
    poll_interval_s: int = Field(default=300, ge=MIN_POLL_S, le=MAX_POLL_S)
    auth: RepoAuth = Field(default_factory=RepoAuth)
    # Protected like the auth secrets; HMAC needs the secret itself.
    webhook_secret: dict[str, Any] | None = None
    status: RepoStatus = Field(default_factory=RepoStatus)
    # Written by the sync: the runners the last good commit pre-authorises.
    runner_keys: list[RunnerKey] = Field(default_factory=list)
    created_by: str | None = None
    created_at: datetime | None = None
    updated_at: datetime | None = None

    @field_validator("id")
    @classmethod
    def _id(cls, value: str) -> str:
        if not REPO_ID_RE.match(value or ""):
            raise ValueError("id: lowercase letters, digits and dashes, at most 40 characters")
        return value

    def item_visibility(self) -> dict[str, Any]:
        """The ownership fields every item of this repository gets."""
        if self.visibility == "team":
            return {"visibility": "team", "team_id": self.team_id, "owner_id": None, "owner_name": None}
        if self.visibility == "private":
            return {"visibility": "private", "team_id": None, "owner_id": self.owner_id, "owner_name": self.owner_name}
        return {"visibility": "public", "team_id": None, "owner_id": None, "owner_name": None}

    def source(self, path: str, commit: str, blob: str) -> ItemSource:
        return ItemSource(repo_id=self.id, repo_name=self.name or self.id, path=path, commit=commit, mode=self.mode, blob=blob)
