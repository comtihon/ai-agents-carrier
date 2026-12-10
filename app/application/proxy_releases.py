"""Carrier's acp-web-proxy release watcher: new releases become the runners' default.

Every ``PROXY_RELEASE_CHECK_INTERVAL_S`` one carrier replica (a lease in
``acp_runner_settings`` picks it) asks GitHub for the latest release of
``ACP_PROXY_REPO``, with the ETag of the last answer so an unchanged release
costs a 304. A release is taken only when

* its tag is a plain ``vX.Y.Z`` (no pre-release suffix), it is neither a draft
  nor a pre-release, and it is newer than the current default;
* it was published by the release workflow's bot (``PROXY_RELEASE_REQUIRE_BOT``,
  ``PROXY_RELEASE_BOT_LOGINS``), not by hand;
* it is at least ``PROXY_RELEASE_SOAK_S`` old, so a bad release can be pulled
  before any machine takes it.

The tag is pinned to the full commit it names, made the global default, and
every connected runner that follows the default (``proxy_auto_update`` on, no
release of its own) is asked to update; offline ones are asked when they
connect. A release is applied once: an operator who moves the default back
keeps it there until the next release. ``PROXY_AUTO_UPDATE_ENABLED=false``
stops the watcher. The outcome of the last check is stored and shown with the
runner versions (``GET /acp/runners/proxy-version``, ``list_runner_versions``).
"""

from __future__ import annotations

import logging
import os
import re
import socket
from datetime import datetime, timedelta
from typing import Any

import httpx

from app.application import runner_updates
from app.application.runners import utcnow
from app.domain.models.runner import ProxyRef

logger = logging.getLogger(__name__)

STATE_KEY = "proxy_release_watch"
LEASE = "proxy-release-watch"
WATCHER = "release-watcher"
STRICT = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
_HOLDER = f"{socket.gethostname()}:{os.getpid()}"


def version_of(tag: str | None) -> tuple[int, int, int] | None:
    m = STRICT.match(tag or "")
    return (int(m[1]), int(m[2]), int(m[3])) if m else None


def _when(value: Any) -> datetime | None:
    if isinstance(value, datetime):
        return value
    if isinstance(value, str) and value:
        try:
            return datetime.fromisoformat(value)
        except ValueError:
            return None
    return None


def _release(doc: dict[str, Any]) -> dict[str, Any]:
    return {
        "tag": str(doc.get("tag_name") or ""),
        "draft": bool(doc.get("draft")),
        "prerelease": bool(doc.get("prerelease")),
        "author": str((doc.get("author") or {}).get("login") or ""),
        "published_at": doc.get("published_at"),
        "url": doc.get("html_url"),
    }


async def status(backend: Any) -> dict[str, Any] | None:
    """The stored outcome of the last check (None: never checked)."""
    return await backend.get_setting(STATE_KEY)


async def check(
    backend: Any, settings: Any, *, client: httpx.AsyncClient | None = None, now: datetime | None = None,
    force: bool = False,
) -> dict[str, Any]:
    """Look for a new release once and apply it; the stored status."""
    now = now or utcnow()
    state = dict(await backend.get_setting(STATE_KEY) or {})
    repo = settings.acp_proxy_repo
    headers = {"Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28"}
    if state.get("etag") and state.get("release") and not force:
        headers["If-None-Match"] = state["etag"]
    own = client is None
    client = client or httpx.AsyncClient(timeout=15)

    async def done(result: str, message: str, **extra: Any) -> dict[str, Any]:
        state.update({"checked_at": now.isoformat(), "result": result, "message": message, **extra})
        await backend.set_setting(STATE_KEY, state)
        log = logger.warning if result == "error" else logger.info
        log("proxy release check: %s (%s)", result, message)
        return state

    try:
        try:
            r = await client.get(f"https://api.github.com/repos/{repo}/releases/latest", headers=headers)
        except httpx.HTTPError as exc:
            return await done("error", f"could not reach GitHub: {exc}")
        if r.status_code == 404:
            return await done("no_release", f"{repo} has no published release")
        if r.status_code == 200:
            state["etag"] = r.headers.get("ETag")
            release = _release(r.json() or {})
            if (state.get("release") or {}).get("tag") == release["tag"]:
                release["sha"] = state["release"].get("sha")
            state["release"] = release
        elif r.status_code != 304:
            return await done("error", f"GitHub answered {r.status_code}")
        release = state.get("release") or {}
        tag = release.get("tag", "")

        if release.get("draft") or release.get("prerelease"):
            return await done("skipped", f"{tag} is a draft or pre-release")
        if version_of(tag) is None:
            return await done("skipped", f"{tag!r} is not a plain vX.Y.Z release")
        if settings.proxy_release_require_bot and release.get("author") not in settings.proxy_release_bot_logins:
            return await done("skipped", f"{tag} was published by {release.get('author') or 'unknown'}, not the release workflow")
        if state.get("applied_tag") == tag:
            return await done("current", f"{tag} was already applied")
        default = await backend.get_default_proxy()
        if default is not None and (version_of(default.ref) or (0, 0, 0)) >= version_of(tag):
            return await done("current", f"the default is {default.ref}; {tag} is not newer")
        published = _when(release.get("published_at"))
        ready_at = (published or now) + timedelta(seconds=settings.proxy_release_soak_s)
        if ready_at > now:
            return await done("soaking", f"{tag} is taken after {ready_at.isoformat()}", ready_at=ready_at.isoformat())
        if not release.get("sha"):
            try:
                _, release["sha"] = await runner_updates.resolve_ref(tag, None, repo=repo, client=client)
            except runner_updates.UpdateError as exc:
                return await done("error", str(exc))
        ref = ProxyRef(ref=tag, sha=release["sha"], set_by=WATCHER, set_at=now)
        asked = await runner_updates.set_target(backend, ref, None)
        return await done("applied", f"default set to {tag} ({release['sha']})", applied_tag=tag, applied_at=now.isoformat(), asked=asked)
    finally:
        if own:
            await client.aclose()


async def tick(backend: Any, settings: Any, *, holder: str = _HOLDER, now: datetime | None = None) -> dict[str, Any] | None:
    """The periodic job: check when the watcher is on and this replica holds the lease."""
    if not settings.proxy_auto_update_enabled or backend is None:
        return None
    now = now or utcnow()
    # Held for (almost) one interval: other replicas' ticks in between skip,
    # and the holder's next tick renews it; if the holder dies, another takes over.
    ttl = max(30, settings.proxy_release_check_interval_s - 60)
    if not await backend.acquire_lease(LEASE, holder, now, now + timedelta(seconds=ttl)):
        return None
    try:
        return await check(backend, settings, now=now)
    except Exception:
        logger.exception("proxy release check failed")
        return None
