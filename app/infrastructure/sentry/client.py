"""Thin Sentry REST client used by the ``sentry`` step and the health probe.

Every call goes to ``<url>/api/0/organizations/<org>/...`` with the
integration's bearer token, through the egress guard (no metadata server, no
private targets unless allowlisted). The token is never logged, never put in a
step output and never forwarded to agents.
"""
from __future__ import annotations

import re
from typing import Any

import httpx

from app.infrastructure.net.egress import guarded_client
from app.infrastructure.net.redact import redact_text

# Sentry issue ids are numeric; the org-scoped endpoints also take a short id
# (PROJ-1A). Anything else would let a template walk the URL path.
_ISSUE_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$")
_ORG_SLUG = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")

# Statuses the issue update endpoint accepts.
ISSUE_STATUSES = ("resolved", "resolvedInNextRelease", "unresolved", "ignored")


class SentryError(Exception):
    """A Sentry call failed; the message is safe to show (no token, no URL secrets)."""

    def __init__(self, message: str, status_code: int | None = None) -> None:
        super().__init__(message)
        self.status_code = status_code


def check_issue_id(issue_id: Any) -> str:
    value = str(issue_id or "").strip()
    if not _ISSUE_ID.match(value):
        raise SentryError(f"invalid Sentry issue id {value[:70]!r}")
    return value


def check_org_slug(org: Any) -> str:
    value = str(org or "").strip()
    if not _ORG_SLUG.match(value):
        raise SentryError("invalid Sentry organization slug")
    return value


def normalize_base_url(url: Any) -> str:
    """``https://host[:port][/prefix]`` without a trailing slash; https only."""
    raw = str(url or "").strip().rstrip("/")
    try:
        parsed = httpx.URL(raw)
    except Exception as exc:  # noqa: BLE001
        raise SentryError("invalid Sentry URL") from exc
    if parsed.scheme != "https" or not parsed.host:
        raise SentryError("the Sentry URL must be an https:// URL")
    if parsed.userinfo or parsed.query or parsed.fragment:
        raise SentryError("the Sentry URL must not carry credentials, a query or a fragment")
    return raw


class SentryClient:
    def __init__(
        self,
        base_url: str,
        org: str,
        token: str,
        *,
        timeout_seconds: float = 15.0,
        transport: httpx.AsyncBaseTransport | None = None,
    ) -> None:
        self._base = normalize_base_url(base_url)
        self._org = check_org_slug(org)
        self._token = token
        self._timeout = timeout_seconds
        self._transport = transport

    @property
    def org(self) -> str:
        return self._org

    def _client(self) -> httpx.AsyncClient:
        headers = {"Authorization": f"Bearer {self._token}", "Accept": "application/json"}
        if self._transport is not None:
            return httpx.AsyncClient(transport=self._transport, timeout=self._timeout, headers=headers)
        return guarded_client(timeout=self._timeout, headers=headers)

    async def _request(self, method: str, path: str, body: dict | None = None, params: dict | None = None) -> Any:
        url = f"{self._base}/api/0/organizations/{self._org}{path}"
        try:
            async with self._client() as client:
                resp = await client.request(method, url, json=body, params=params)
        except httpx.HTTPError as exc:
            raise SentryError(f"Sentry unreachable: {type(exc).__name__}") from exc
        if resp.status_code >= 400:
            detail = redact_text(resp.text[:300]) if resp.text else ""
            raise SentryError(
                f"Sentry answered {resp.status_code} to {method} {path}: {detail}".rstrip(": "),
                status_code=resp.status_code,
            )
        if not resp.content:
            return {}
        try:
            return resp.json()
        except ValueError:
            return {"text": redact_text(resp.text[:2000])}

    # ── probes ────────────────────────────────────────────────────────────

    async def get_organization(self) -> dict:
        return await self._request("GET", "/")

    # ── issues ────────────────────────────────────────────────────────────

    async def get_issue(self, issue_id: Any) -> dict:
        return await self._request("GET", f"/issues/{check_issue_id(issue_id)}/")

    async def list_issues(self, query: str = "is:unresolved", *, limit: int = 100, stats_period: str = "") -> list[dict]:
        """The organization's issues matching *query* (Sentry search syntax),
        newest activity first; at most *limit* (one page, max 100)."""
        params: dict[str, Any] = {"query": query, "limit": max(1, min(int(limit), 100)), "sort": "date"}
        if stats_period:
            params["statsPeriod"] = stats_period
        data = await self._request("GET", "/issues/", params=params)
        return [i for i in data if isinstance(i, dict)] if isinstance(data, list) else []

    async def get_latest_event(self, issue_id: Any) -> dict:
        return await self._request("GET", f"/issues/{check_issue_id(issue_id)}/events/latest/")

    async def update_issue(self, issue_id: Any, changes: dict[str, Any]) -> dict:
        return await self._request("PUT", f"/issues/{check_issue_id(issue_id)}/", changes)

    async def set_status(self, issue_id: Any, status: str) -> dict:
        if status not in ISSUE_STATUSES:
            raise SentryError(f"unknown Sentry issue status {status!r}; one of {', '.join(ISSUE_STATUSES)}")
        return await self.update_issue(issue_id, {"status": status})

    async def assign(self, issue_id: Any, assignee: str) -> dict:
        # "" unassigns; otherwise a username/email, "user:<id>" or "team:<id>".
        return await self.update_issue(issue_id, {"assignedTo": assignee or ""})

    async def comment(self, issue_id: Any, text: str) -> dict:
        if not (text or "").strip():
            raise SentryError("a Sentry comment needs text")
        return await self._request("POST", f"/issues/{check_issue_id(issue_id)}/comments/", {"text": text})
