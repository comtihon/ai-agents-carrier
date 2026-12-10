"""Which acp-web-proxy release each runner runs, and asking runners to move to it.

Carrier is the control plane: it stores a release (tag pinned to a commit) per
runner and a global default, and asks a connected runner that runs another
commit to update with ``_proxy/update {ref, sha}`` on its control socket. The
machine decides whether it accepts (``updates:`` in its own config.yaml, which
carrier cannot change), installs only from its configured source, applies the
update when idle and rolls back on its own; it reports progress with
``_proxy/update_status`` notifications, stored as ``Runner.update_status``.

A runner follows the default only while ``Runner.proxy_auto_update`` is on
(the default); carrier's release watcher (app.application.proxy_releases) moves
the default to each new release. A release set on the runner itself always
wins, whatever the flag says.

A runner is asked when it connects, so an offline runner updates on its next
connect. A release that failed (or was refused) on a runner's current build is
not asked for again on reconnect; setting it again, or a retry, asks once more.
"""

from __future__ import annotations

import logging
import re
from typing import Any

import httpx

from app.application.runners import RunnerOffline, get_runner_hub, utcnow
from app.domain.models.runner import ProxyRef, Runner, RunnerUpdateStatus

__all__ = ["ProxyRef", "UpdateError", "request_update", "record_status", "resolve_ref", "set_target", "summary", "target"]

logger = logging.getLogger(__name__)

TAG = re.compile(r"^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$")
SHA = re.compile(r"^[0-9a-f]{40}$")
# Settled states: nothing more will come from the runner for that release.
FINAL = {"done", "failed", "refused", "unsupported"}
# States in which carrier waits for the runner instead of asking again.
IN_PROGRESS = {"requested", "accepted", "waiting", "installing", "restarting"}
STATES = FINAL | IN_PROGRESS


class UpdateError(ValueError):
    pass


async def resolve_ref(ref: str, sha: str | None, *, repo: str, client: httpx.AsyncClient | None = None) -> tuple[str, str]:
    """Validate a release; without *sha*, look up the commit the tag names on GitHub."""
    ref = (ref or "").strip()
    if not TAG.match(ref):
        raise UpdateError(f"ref must be a release tag like v1.2.3 (branches are not allowed), got '{ref}'")
    if sha:
        sha = sha.strip().lower()
        if not SHA.match(sha):
            raise UpdateError("sha must be a full 40-character commit")
        return ref, sha
    url = f"https://api.github.com/repos/{repo}/commits/{ref}"
    own = client is None
    client = client or httpx.AsyncClient(timeout=15)
    try:
        r = await client.get(url, headers={"Accept": "application/vnd.github+json"})
    except httpx.HTTPError as exc:
        raise UpdateError(f"could not look up {ref} on GitHub ({exc}); pass sha") from exc
    finally:
        if own:
            await client.aclose()
    if r.status_code == 404 or r.status_code == 422:
        raise UpdateError(f"{repo} has no tag {ref}")
    if r.status_code != 200:
        raise UpdateError(f"GitHub answered {r.status_code} for {ref}; pass sha")
    found = str((r.json() or {}).get("sha", ""))
    if not SHA.match(found):
        raise UpdateError(f"GitHub returned no commit for {ref}")
    return ref, found


def target(runner: Runner, default: ProxyRef | None) -> ProxyRef | None:
    if runner.desired_proxy is not None:
        return runner.desired_proxy
    return default if runner.proxy_auto_update else None


def summary(runner: Runner, default: ProxyRef | None) -> dict[str, Any]:
    """Version fields of a runner for the API and the management tools."""
    t = target(runner, default)
    return {
        "version": runner.version,
        "commit": runner.commit,
        "auto_update": runner.proxy_auto_update,
        "target": {"ref": t.ref, "sha": t.sha, "source": "runner" if runner.desired_proxy else "default"} if t else None,
        "up_to_date": None if t is None or not runner.commit else runner.commit == t.sha,
        "updates": runner.updates.model_dump() if runner.updates else None,
        "update_status": runner.update_status.model_dump(mode="json") if runner.update_status else None,
    }


async def _set_status(
    backend: Any, runner_id: str, state: str, ref: str | None, sha: str | None, error: str | None = None,
    from_commit: str | None = None,
) -> None:
    status = RunnerUpdateStatus(
        state=state, ref=ref, sha=sha, error=(error or None) and str(error)[:1000], updated_at=utcnow(), from_commit=from_commit,
    )
    await backend.update_runner(runner_id, {"update_status": status.model_dump()})


async def request_update(backend: Any, runner_id: str, *, force: bool = False) -> str:
    """Ask a connected runner to move to its target release; what happened, in words."""
    runner = await backend.get_runner(runner_id)
    if runner is None:
        return "unknown runner"
    t = target(runner, await backend.get_default_proxy())
    if t is None:
        return "no target version"
    if runner.commit and runner.commit == t.sha:
        st = runner.update_status
        if st is not None and st.sha == t.sha and st.state != "done":
            await _set_status(backend, runner_id, "done", t.ref, t.sha)
        return "up to date"
    here = runner.commit or None
    if runner.updates is not None and runner.updates.mode != "carrier":
        await _set_status(backend, runner_id, "refused", t.ref, t.sha, "updates are turned off on this machine", here)
        return "updates off on the machine"
    st = runner.update_status
    if not force and st is not None and st.sha == t.sha and st.state in FINAL - {"done"} and st.from_commit == here:
        # It failed or was refused on this very build: do not ask again on
        # every reconnect (an operator's retry does).
        return f"not asked again ({st.state})"
    session = get_runner_hub().sessions.get(runner_id)
    if session is None or session.closed:
        await _set_status(backend, runner_id, "requested", t.ref, t.sha, "runner offline; asked when it connects", here)
        return "offline; asked when it connects"
    await _set_status(backend, runner_id, "requested", t.ref, t.sha, None, here)
    try:
        result = await session.request("_proxy/update", {"ref": t.ref, "sha": t.sha}, timeout=30)
    except RunnerOffline:
        return "offline; asked when it connects"
    except TimeoutError:
        await _set_status(backend, runner_id, "failed", t.ref, t.sha, "the runner did not answer the update request", here)
        return "no answer"
    except RuntimeError as exc:
        if "unknown method" in str(exc):
            await _set_status(backend, runner_id, "unsupported", t.ref, t.sha,
                              "this acp-web-proxy version cannot update itself; run `acp-web-proxy install` on the machine once", here)
            return "unsupported"
        await _set_status(backend, runner_id, "failed", t.ref, t.sha, str(exc), here)
        return f"failed: {exc}"
    result = result if isinstance(result, dict) else {}
    state = str(result.get("state") or ("accepted" if result.get("accepted") else "refused"))
    if state not in STATES:
        state = "accepted" if result.get("accepted") else "refused"
    # A runner that refuses or is already done reports nothing more.
    if state in FINAL or not result.get("accepted"):
        await _set_status(backend, runner_id, state, t.ref, t.sha, result.get("reason"), here)
    else:
        await _set_status(backend, runner_id, state, t.ref, t.sha, None, here)
    return state


async def record_status(backend: Any, runner_id: str, params: dict[str, Any]) -> None:
    """A runner's ``_proxy/update_status`` notification."""
    state = params.get("state")
    if state not in STATES:
        return
    ref = params.get("ref") if isinstance(params.get("ref"), str) else None
    sha = params.get("sha") if isinstance(params.get("sha"), str) else None
    error = params.get("error") if isinstance(params.get("error"), str) else None
    runner = await backend.get_runner(runner_id)
    before = runner.update_status.from_commit if runner and runner.update_status else None
    await _set_status(backend, runner_id, state, ref and ref[:64], sha and sha[:40], error, before)
    log = logger.warning if state == "failed" else logger.info
    log("runner %s update %s: %s %s", runner_id, ref or sha, state, error or "")


async def set_target(
    backend: Any, ref: ProxyRef | None, runner_ids: list[str] | None, *, ask: bool = True,
) -> dict[str, str]:
    """Set (or with None clear) the target of some runners, or the default when *runner_ids* is None.

    Online runners the change affects are asked to update at once; the result
    maps each to what happened.
    """
    if runner_ids is None:
        await backend.set_default_proxy(ref)
        affected = [r.id for r in await backend.list_runners() if r.desired_proxy is None and r.proxy_auto_update]
    else:
        for rid in runner_ids:
            await backend.update_runner(rid, {"desired_proxy": ref.model_dump() if ref else None})
        affected = list(runner_ids)
    out: dict[str, str] = {}
    if not ask:
        return out
    for rid in affected:
        try:
            out[rid] = await request_update(backend, rid, force=True)
        except Exception as exc:  # one runner must not stop the others
            logger.exception("asking runner %s to update failed", rid)
            out[rid] = f"error: {exc}"
    return out
