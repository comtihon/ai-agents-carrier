"""The GitHub App manifest: what carrier asks GitHub to create in one click.

GitHub's "Registering a GitHub App from a manifest" flow: the browser POSTs a
JSON manifest to ``<web>/settings/apps/new?state=…`` (or an organization's
``<web>/organizations/<org>/settings/apps/new``), the admin confirms on
GitHub, and GitHub redirects to the manifest's ``redirect_url`` with a
``code`` that carrier exchanges for the App's ID, slug, private key, webhook
secret and OAuth credentials (:meth:`GitHubIntegration.complete_manifest`).

:data:`APP_PERMISSIONS` and :data:`APP_EVENTS` are the single source of what
the integration needs on GitHub: the manifest is built from them, and the
tests check that ``docs/github.md`` (the manual-setup fallback) lists the same.
"""
from __future__ import annotations

from typing import Any
from urllib.parse import quote, urlencode

from app.infrastructure.integration_settings import IntegrationConfigError, host_of

# Repository permissions of the App, in the manifest's vocabulary.
APP_PERMISSIONS: dict[str, str] = {
    "contents": "write",            # create branches; merge
    "pull_requests": "write",       # read, open, merge, comment on and label pull requests
    "issues": "write",              # read, comment on and label issues (issues / issue_comment events)
    "checks": "read",               # check runs of a commit (auto-merge, check_run events)
    "statuses": "read",             # the commit's combined status (auto-merge)
    "metadata": "read",             # mandatory for every App
    "vulnerability_alerts": "read", # Dependabot alerts: dependabot_alert events (GitHub's manifest name)
}

# Webhook events the App subscribes to. ``installation`` and
# ``installation_repositories`` are always sent and cannot be listed.
APP_EVENTS: tuple[str, ...] = (
    "check_run", "check_suite", "pull_request", "push", "dependabot_alert", "issues", "issue_comment",
)

# The manifest flow's state: KMS-sealed under this field name, marked with this kind.
STATE_FIELD = "manifest_state"
STATE_KIND = "manifest"

# GitHub refuses App names longer than this.
MAX_APP_NAME = 34
_MAX_LOGIN = 39


def default_app_name(base_url: str | None) -> str:
    """``carrier (<host>)``, cut to what GitHub accepts. GitHub App names
    are unique across GitHub, so the host makes a clash unlikely."""
    host = host_of(base_url) or "self-hosted"
    name = f"carrier ({host})"
    if len(name) <= MAX_APP_NAME:
        return name
    return f"carrier ({host[: MAX_APP_NAME - len('carrier ()')]})"


def check_app_name(name: str | None, base_url: str | None) -> str:
    text = " ".join(str(name or "").split())
    if not text:
        return default_app_name(base_url)
    if len(text) > MAX_APP_NAME:
        raise IntegrationConfigError(f"GitHub App names have at most {MAX_APP_NAME} characters")
    return text


def check_org(org: str | None) -> str:
    """An organization login, or ``""`` for the admin's personal account."""
    text = str(org or "").strip()
    if not text:
        return ""
    if (
        len(text) > _MAX_LOGIN
        or text.startswith("-")
        or text.endswith("-")
        or not all(c.isascii() and (c.isalnum() or c == "-") for c in text)
    ):
        raise IntegrationConfigError(f"not a GitHub organization name: {text!r}")
    return text


def build_manifest(
    *,
    name: str,
    base_url: str,
    events_url: str,
    setup_url: str,
    redirect_url: str,
    public: bool,
) -> dict[str, Any]:
    """The manifest GitHub creates the App from. No secret in it: GitHub
    generates the key and the webhook secret and hands them over on the
    code conversion."""
    return {
        "name": name,
        "url": base_url,
        "hook_attributes": {"url": events_url, "active": True},
        "redirect_url": redirect_url,
        "setup_url": setup_url,
        "setup_on_update": True,
        "public": bool(public),
        "default_permissions": dict(APP_PERMISSIONS),
        "default_events": list(APP_EVENTS),
    }


def new_app_url(web_url: str, org: str, state: str) -> str:
    """Where the browser POSTs the manifest: the personal account's or an
    organization's *New GitHub App* page."""
    base = web_url.rstrip("/")
    path = f"/organizations/{quote(org, safe='')}/settings/apps/new" if org else "/settings/apps/new"
    return f"{base}{path}?{urlencode({'state': state})}"
