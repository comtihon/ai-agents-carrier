"""The acp-web-proxy release watcher (app.application.proxy_releases)."""

from __future__ import annotations

from datetime import UTC, datetime, timedelta
from types import SimpleNamespace

import httpx
import pytest

from app.application import proxy_releases
from app.domain.models.runner import ProxyRef, Runner
from app.infrastructure.persistence.runner_backend import InMemoryRunnerBackend

SHA = "c" * 40
NOW = datetime(2026, 12, 10, 18, 0, tzinfo=UTC)


def _settings(**over):
    base = {
        "acp_proxy_repo": "o/r", "proxy_auto_update_enabled": True, "proxy_release_check_interval_s": 3600,
        "proxy_release_soak_s": 3600, "proxy_release_require_bot": True, "proxy_release_bot_logins": ["github-actions[bot]"],
    }
    base.update(over)
    return SimpleNamespace(**base)


class GitHub:
    def __init__(self, **release):
        self.release = {
            "tag_name": "v0.6.0", "draft": False, "prerelease": False,
            "author": {"login": "github-actions[bot]"},
            "published_at": (NOW - timedelta(hours=2)).isoformat().replace("+00:00", "Z"),
            "html_url": "https://github.com/o/r/releases/tag/v0.6.0",
        }
        self.release.update(release)
        self.calls: list[tuple[str, str | None]] = []
        self.status = 200

    def handler(self, request: httpx.Request) -> httpx.Response:
        self.calls.append((request.url.path, request.headers.get("If-None-Match")))
        if request.url.path.endswith("/releases/latest"):
            if self.status != 200:
                return httpx.Response(self.status, json={})
            etag = f'"{self.release["tag_name"]}"'
            if request.headers.get("If-None-Match") == etag:
                return httpx.Response(304)
            return httpx.Response(200, json=self.release, headers={"ETag": etag})
        if request.url.path.endswith(f"/commits/{self.release['tag_name']}"):
            return httpx.Response(200, json={"sha": SHA})
        return httpx.Response(404, json={})

    def client(self) -> httpx.AsyncClient:
        return httpx.AsyncClient(transport=httpx.MockTransport(self.handler))


async def _backend(*runners: Runner) -> InMemoryRunnerBackend:
    b = InMemoryRunnerBackend()
    for r in runners:
        await b.save_runner(r)
    return b


async def _check(backend, gh, now=NOW, **settings):
    async with gh.client() as client:
        return await proxy_releases.check(backend, _settings(**settings), client=client, now=now)


async def test_a_new_bot_release_becomes_the_default_of_runners_that_follow_it():
    backend = await _backend(
        Runner(id="on", owner_id="u"),
        Runner(id="off", owner_id="u", proxy_auto_update=False),
        Runner(id="pinned", owner_id="u", desired_proxy=ProxyRef(ref="v0.4.0", sha="d" * 40)),
    )
    gh = GitHub()
    state = await _check(backend, gh)
    assert state["result"] == "applied", state
    default = await backend.get_default_proxy()
    assert (default.ref, default.sha, default.set_by) == ("v0.6.0", SHA, "release-watcher")
    # Only the runner that follows the default is asked (offline: on connect).
    assert set(state["asked"]) == {"on"}
    assert (await backend.get_runner("on")).update_status.state == "requested"
    assert (await backend.get_runner("off")).update_status is None
    assert (await backend.get_setting("proxy_release_watch"))["applied_tag"] == "v0.6.0"


async def test_unchanged_release_is_a_304_and_not_applied_twice():
    backend = await _backend()
    gh = GitHub()
    await _check(backend, gh)
    # An operator moves the default back: it stays until the next release.
    await backend.set_default_proxy(ProxyRef(ref="v0.5.0", sha="e" * 40, set_by="admin"))
    state = await _check(backend, gh, now=NOW + timedelta(hours=1))
    assert state["result"] == "current"
    assert gh.calls[-1] == ("/repos/o/r/releases/latest", '"v0.6.0"')
    assert (await backend.get_default_proxy()).ref == "v0.5.0"


@pytest.mark.parametrize("release, reason", [
    ({"prerelease": True}, "pre-release"),
    ({"draft": True}, "draft"),
    ({"tag_name": "v0.6.0-rc.1"}, "plain"),
    ({"tag_name": "nightly"}, "plain"),
    ({"author": {"login": "someone"}}, "release workflow"),
])
async def test_releases_that_are_not_taken(release, reason):
    backend = await _backend()
    state = await _check(backend, GitHub(**release))
    assert state["result"] == "skipped" and reason in state["message"]
    assert await backend.get_default_proxy() is None


async def test_hand_made_release_is_taken_when_the_bot_is_not_required():
    backend = await _backend()
    state = await _check(backend, GitHub(author={"login": "someone"}), proxy_release_require_bot=False)
    assert state["result"] == "applied"


async def test_a_fresh_release_soaks_first():
    backend = await _backend()
    gh = GitHub(published_at=(NOW - timedelta(minutes=10)).isoformat())
    state = await _check(backend, gh)
    assert state["result"] == "soaking" and state["ready_at"]
    assert await backend.get_default_proxy() is None
    state = await _check(backend, gh, now=NOW + timedelta(hours=1))
    assert state["result"] == "applied"


async def test_older_release_does_not_replace_a_newer_default():
    backend = await _backend()
    await backend.set_default_proxy(ProxyRef(ref="v0.7.0", sha="f" * 40))
    state = await _check(backend, GitHub())
    assert state["result"] == "current"
    assert (await backend.get_default_proxy()).ref == "v0.7.0"


async def test_github_errors_are_recorded():
    backend = await _backend()
    gh = GitHub()
    gh.status = 403
    state = await _check(backend, gh)
    assert state["result"] == "error" and "403" in state["message"]
    gh.status = 404
    assert (await _check(backend, gh))["result"] == "no_release"


async def test_one_replica_checks_per_interval(monkeypatch):
    backend = await _backend()
    seen: list[str] = []

    async def fake_check(b, s, now=None, **_):
        seen.append("checked")
        return {"result": "current"}

    monkeypatch.setattr(proxy_releases, "check", fake_check)
    s = _settings()
    assert await proxy_releases.tick(backend, s, holder="a", now=NOW) is not None
    assert await proxy_releases.tick(backend, s, holder="b", now=NOW + timedelta(minutes=30)) is None
    # The holder renews; after its lease ran out another replica takes over.
    assert await proxy_releases.tick(backend, s, holder="a", now=NOW + timedelta(hours=1)) is not None
    assert await proxy_releases.tick(backend, s, holder="b", now=NOW + timedelta(hours=3)) is not None
    assert len(seen) == 3
    assert await proxy_releases.tick(backend, _settings(proxy_auto_update_enabled=False), holder="a", now=NOW + timedelta(hours=9)) is None
