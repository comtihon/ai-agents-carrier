"""A GitHub App installation carrier acts on (app.infrastructure.github)."""
from __future__ import annotations

from datetime import datetime

from pydantic import BaseModel, Field


class GitHubInstallation(BaseModel):
    installation_id: int
    account: str = ""
    account_type: str = ""          # Organization | User
    repository_selection: str = "selected"  # all | selected
    repositories: list[str] = Field(default_factory=list)  # owner/name
    suspended: bool = False
    html_url: str = ""              # the installation's settings page on GitHub
    created_by: str | None = None   # the carrier user who started the install
    created_at: datetime | None = None
    updated_at: datetime | None = None
