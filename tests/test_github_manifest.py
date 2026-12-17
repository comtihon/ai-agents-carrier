"""GitHub integration: "Create GitHub App" through GitHub's App manifest flow.

The manifest's content, the sealed single-use state, the code conversion
(through a fake :class:`GitHubManifestApi`) and the already-configured guard.
Nothing here calls GitHub.
"""
from __future__ import annotations

import json
import logging
import re
from pathlib import Path
from urllib.parse import parse_qs, urlparse

import httpx
import pytest
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from httpx import ASGITransport, AsyncClient

from app.api.app import create_app
from app.infrastructure.github.client import GitHubApiError, GitHubManifestRestApi
from app.infrastructure.github.manifest import APP_EVENTS, APP_PERMISSIONS, MAX_APP_NAME, default_app_name
from app.infrastructure.integration_settings import IntegrationConfigError
from tests.github_fakes import KMS, KMS_VERSION, WEBHOOK_SECRET, configured, integration, settings
from tests.test_github_routing import _container

BASE = "https://carrier.example.com"
EVENTS = f"{BASE}/api/v1/integrations/github/events"
SETUP = f"{BASE}/api/v1/integrations/github/setup"
CALLBACK = f"{BASE}/api/v1/integrations/github/manifest/callback"

_RSA = rsa.generate_private_key(public_exponent=65537, key_size=2048)
PEM = _RSA.private_bytes(
    serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption(),
).decode()
NEW_WEBHOOK_SECRET = "gh-manifest-webhook-secret-value"
NEW_CLIENT_SECRET = "gh-manifest-client-secret-value"


class FakeManifestApi:
    """GitHub's ``POST /app-manifests/{code}/conversions``: each code works once."""

    def __init__(self) -> None:
        self.codes = {"good-code"}
        self.calls: list[str] = []

    async def convert_manifest(self, code: str) -> dict:
        self.calls.append(code)
        if code not in self.codes:
            raise GitHubApiError("GitHub converting the App manifest code failed: HTTP 404: Not Found", 404)
        self.codes.discard(code)
        return {
            "id": 98765, "slug": "carrier-carrier-example-com", "name": "carrier (carrier.example.com)",
            "owner": {"login": "acme"}, "client_id": "Iv1.manifest", "client_secret": NEW_CLIENT_SECRET,
            "webhook_secret": NEW_WEBHOOK_SECRET, "pem": PEM,
        }


def _manifest_integration(cfg_settings=None, **kw):
    api = FakeManifestApi()
    integ, _, _ = integration(cfg_settings, manifest_api_factory=lambda api_url: api, **kw)
    return integ, api


async def _start(integ, **kw):
    return await integ.start_manifest(
        base_url=BASE, events_url=EVENTS, setup_url=SETUP, redirect_url=CALLBACK,
        actor=kw.pop("actor", "admin@example.com"), **kw,
    )


def _state(started) -> str:
    return parse_qs(urlparse(started["post_url"]).query)["state"][0]


# ── the manifest ─────────────────────────────────────────────────────────────

async def test_manifest_is_built_from_base_url_and_the_permission_constants():
    integ, _ = _manifest_integration()
    started = await _start(integ)
    m = started["manifest"]
    assert m["name"] == "carrier (carrier.example.com)" and m["url"] == BASE
    assert m["hook_attributes"] == {"url": EVENTS, "active": True}
    assert m["setup_url"] == SETUP and m["setup_on_update"] is True
    assert m["redirect_url"] == CALLBACK
    assert m["public"] is False
    assert m["default_permissions"] == APP_PERMISSIONS
    assert m["default_events"] == list(APP_EVENTS)
    assert APP_PERMISSIONS["contents"] == APP_PERMISSIONS["pull_requests"] == "write"
    assert {"checks", "metadata", "vulnerability_alerts"} <= set(APP_PERMISSIONS)
    assert set(APP_EVENTS) == {"check_run", "check_suite", "pull_request", "push", "dependabot_alert",
                               "issues", "issue_comment"}
    assert APP_PERMISSIONS["issues"] == "write"
    # No secret travels in the manifest: GitHub generates them.
    assert "secret" not in json.dumps(m).lower()
    url = urlparse(started["post_url"])
    assert (url.scheme, url.netloc, url.path) == ("https", "github.com", "/settings/apps/new")


async def test_public_toggle_org_and_name():
    integ, _ = _manifest_integration()
    started = await _start(integ, org="acme-corp", name="My carrier", public=True)
    assert started["manifest"]["public"] is True and started["manifest"]["name"] == "My carrier"
    assert urlparse(started["post_url"]).path == "/organizations/acme-corp/settings/apps/new"
    with pytest.raises(IntegrationConfigError, match="organization"):
        await _start(integ, org="acme/../evil")
    with pytest.raises(IntegrationConfigError, match="34"):
        await _start(integ, name="x" * (MAX_APP_NAME + 1))
    long = default_app_name("https://a-very-long-carrier-hostname.example.com")
    assert len(long) <= MAX_APP_NAME and long.startswith("carrier (")


async def test_enterprise_server_hosts_come_from_the_request_or_the_deployment():
    integ, _ = _manifest_integration(settings(GITHUB_SECRET_KMS_KEY=KMS, GITHUB_WEB_URL="https://ghe.example.com",
                                              GITHUB_API_URL="https://ghe.example.com/api/v3"))
    started = await _start(integ, org="acme")
    assert started["post_url"].startswith("https://ghe.example.com/organizations/acme/settings/apps/new?state=")
    other, _ = _manifest_integration()
    assert (await _start(other, web_url="https://git.corp.example"))["post_url"].startswith(
        "https://git.corp.example/settings/apps/new?",
    )


def test_docs_list_the_same_permissions_and_events_as_the_manifest():
    doc = (Path(__file__).resolve().parents[1] / "docs" / "github.md").read_text(encoding="utf-8")
    labels = {"contents": "Contents", "pull_requests": "Pull requests", "issues": "Issues", "checks": "Checks",
              "statuses": "Commit statuses", "metadata": "Metadata", "vulnerability_alerts": "Dependabot alerts"}
    events = {"check_run": "Check run", "check_suite": "Check suite", "pull_request": "Pull request",
              "push": "Push", "dependabot_alert": "Dependabot alert", "issues": "Issues",
              "issue_comment": "Issue comment"}
    assert set(labels) == set(APP_PERMISSIONS) and set(events) == set(APP_EVENTS)
    perm_row = next(line for line in doc.splitlines() if line.startswith("| Repository permissions"))
    for key, label in labels.items():
        access = "read & write" if APP_PERMISSIONS[key] == "write" else "read-only"
        assert f"**{label}** {access}" in perm_row, key
    assert len(re.findall(r"\*\*[A-Z][a-z ]+\*\* (?:read & write|read-only)", perm_row)) == len(APP_PERMISSIONS)
    event_row = next(line for line in doc.splitlines() if line.startswith("| Subscribe to events"))
    for label in events.values():
        assert f"**{label}**" in event_row, label


# ── the state ────────────────────────────────────────────────────────────────

async def test_wrong_expired_and_reused_states_are_refused():
    now = [1_000_000.0]
    integ, api = _manifest_integration(clock=lambda: now[0])
    state = _state(await _start(integ))
    for bad in (None, "", "not-a-state", state[:-4] + "AAAA", state + "A"):
        with pytest.raises(IntegrationConfigError, match="expired or was not issued"):
            await integ.complete_manifest(code="good-code", state=bad, base_url=BASE)
    # Sealed for this carrier only: another host cannot open it.
    with pytest.raises(IntegrationConfigError, match="expired or was not issued"):
        await integ.complete_manifest(code="good-code", state=state, base_url="https://other.example.com")
    # An install state (signed with another key, other claims) is no manifest state.
    installed, _, _ = await configured()
    install_state = parse_qs(urlparse(await installed.install_url(actor="a")).query)["state"][0]
    with pytest.raises(IntegrationConfigError, match="expired or was not issued"):
        await integ.complete_manifest(code="good-code", state=install_state, base_url=BASE)
    assert api.calls == [] and integ._store.doc is None

    expired = _state(await _start(integ))
    now[0] += 3601
    with pytest.raises(IntegrationConfigError, match="expired or was not issued"):
        await integ.complete_manifest(code="good-code", state=expired, base_url=BASE)
    assert api.calls == []

    fresh = _state(await _start(integ))
    assert (await integ.complete_manifest(code="good-code", state=fresh, base_url=BASE))["status"] == "created"
    with pytest.raises(IntegrationConfigError, match="expired or was not issued"):
        await integ.complete_manifest(code="good-code", state=fresh, base_url=BASE)
    assert api.calls == ["good-code"]


async def test_state_is_bound_to_the_initiating_admin():
    integ, _ = _manifest_integration()
    await integ.complete_manifest(code="good-code", state=_state(await _start(integ, actor="root@example.com")),
                                  base_url=BASE)
    assert integ._store.doc["updated_by"] == "root@example.com"


# ── the code conversion ──────────────────────────────────────────────────────

async def test_conversion_stores_the_app_with_secrets_encrypted_and_never_returned(caplog):
    integ, _ = _manifest_integration()
    started = await _start(integ)
    with caplog.at_level(logging.DEBUG):
        result = await integ.complete_manifest(code="good-code", state=_state(started), base_url=BASE)
    assert result == {"status": "created", "app_id": "98765", "app_slug": "carrier-carrier-example-com"}
    secrets = (PEM.splitlines()[1], NEW_WEBHOOK_SECRET, NEW_CLIENT_SECRET)
    raw = json.dumps(integ._store.doc, default=str)
    for secret in secrets:
        assert secret not in raw and secret not in json.dumps(result) and secret not in caplog.text
    doc = integ._store.doc
    for field in ("private_key", "webhook_secret", "client_secret"):
        assert doc[field]["secret_enc"].startswith("kms1:")
    assert (doc["app_id"], doc["app_slug"], doc["client_id"], doc["kms_key_version"]) == (
        "98765", "carrier-carrier-example-com", "Iv1.manifest", "",
    )
    cfg = await integ.config()
    assert (cfg.source, cfg.private_key, cfg.webhook_secret, cfg.client_secret) == (
        "ui", PEM.strip(), NEW_WEBHOOK_SECRET, NEW_CLIENT_SECRET,
    )
    view = await integ.describe(webhook_url=EVENTS, setup_url=SETUP)
    for secret in secrets:
        assert secret not in json.dumps(view)
    # The next step, "Install on GitHub", is ready.
    assert view["can_install"] and view["source"] == "ui"
    assert "/apps/carrier-carrier-example-com/installations/new" in await integ.install_url(actor="a")


async def test_a_refused_code_stores_nothing():
    integ, api = _manifest_integration()
    with pytest.raises(IntegrationConfigError, match="HTTP 404"):
        await integ.complete_manifest(code="stale-code", state=_state(await _start(integ)), base_url=BASE)
    with pytest.raises(IntegrationConfigError, match="no manifest code"):
        await integ.complete_manifest(code=None, state=_state(await _start(integ)), base_url=BASE)
    assert integ._store.doc is None and api.calls == ["stale-code"]


async def test_rest_conversion_posts_the_code_and_never_logs_the_answer(caplog):
    seen: list[tuple[str, str]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append((request.method, request.url.path))
        if request.url.path.endswith("/bad/conversions"):
            return httpx.Response(422, json={"message": "Validation Failed"})
        return httpx.Response(201, json={"id": 1, "slug": "s", "pem": PEM, "webhook_secret": NEW_WEBHOOK_SECRET})

    api = GitHubManifestRestApi("https://api.github.com", http=httpx.AsyncClient(transport=httpx.MockTransport(handler)))
    with caplog.at_level(logging.DEBUG):
        data = await api.convert_manifest("abc123")
        with pytest.raises(GitHubApiError, match="HTTP 422: Validation Failed"):
            await api.convert_manifest("bad")
    assert data["slug"] == "s" and seen == [("POST", "/app-manifests/abc123/conversions"),
                                            ("POST", "/app-manifests/bad/conversions")]
    assert NEW_WEBHOOK_SECRET not in caplog.text and "PRIVATE KEY" not in caplog.text
    with pytest.raises(GitHubApiError, match="not a GitHub manifest code"):
        await api.convert_manifest("../../user")
    assert len(seen) == 2


# ── the already-configured guard ─────────────────────────────────────────────

async def test_an_existing_app_is_kept_unless_replaced_explicitly():
    integ, api = _manifest_integration()
    await integ.save({"app_id": "1234", "app_slug": "carrier-test", "kms_key_version": KMS_VERSION,
                      "webhook_secret": {"value": WEBHOOK_SECRET}}, actor=None)
    with pytest.raises(IntegrationConfigError, match="already configured") as refused:
        await _start(integ)
    assert refused.value.status_code == 409
    started = await _start(integ, replace=True)
    await integ.complete_manifest(code="good-code", state=_state(started), base_url=BASE)
    assert (await integ.config()).app_id == "98765"


async def test_a_deployment_app_counts_as_configured():
    integ, _ = _manifest_integration(settings(GITHUB_APP_ID="777", GITHUB_APP_KMS_KEY_VERSION=KMS_VERSION,
                                              GITHUB_APP_WEBHOOK_SECRET=WEBHOOK_SECRET, GITHUB_SECRET_KMS_KEY=KMS))
    with pytest.raises(IntegrationConfigError, match="already configured"):
        await _start(integ)
    await integ.complete_manifest(code="good-code", state=_state(await _start(integ, replace=True)), base_url=BASE)
    assert (await integ.config()).source == "ui"


async def test_an_app_configured_meanwhile_is_not_overwritten():
    integ, api = _manifest_integration()
    state = _state(await _start(integ))
    await integ.save({"app_id": "1234", "kms_key_version": KMS_VERSION}, actor=None)
    with pytest.raises(IntegrationConfigError, match="configured meanwhile"):
        await integ.complete_manifest(code="good-code", state=state, base_url=BASE)
    assert (await integ.config()).app_id == "1234" and api.calls == []


async def test_no_kms_key_refuses_before_the_app_exists():
    integ, _ = _manifest_integration(settings())
    with pytest.raises(IntegrationConfigError, match="KMS"):
        await _start(integ)
    assert (await integ.describe(webhook_url=EVENTS, setup_url=SETUP))["can_create_app"] is False


# ── routes ───────────────────────────────────────────────────────────────────

async def test_manifest_routes_redirect_to_the_ui():
    integ, _ = _manifest_integration()
    app = create_app()
    app.state.container = _container(integ)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        view = (await c.get("/api/v1/integrations/github")).json()
        started = (await c.post("/api/v1/integrations/github/manifest", json={"public": True})).json()
        state = _state(started)
        bad = await c.get(f"/api/v1/integrations/github/manifest/callback?code=good-code&state={state}x")
        ok = await c.get(f"/api/v1/integrations/github/manifest/callback?code=good-code&state={state}")
        again = await c.post("/api/v1/integrations/github/manifest", json={})
    assert view["can_create_app"] is True
    assert started["manifest"]["redirect_url"] == CALLBACK and started["manifest"]["public"] is True
    assert started["manifest"]["hook_attributes"]["url"] == EVENTS
    assert bad.status_code == 302 and bad.headers["location"] == "https://ui.example.com/#github-app-error"
    assert ok.status_code == 302 and ok.headers["location"] == "https://ui.example.com/#github-app-created"
    for secret in (NEW_WEBHOOK_SECRET, NEW_CLIENT_SECRET, "PRIVATE KEY"):
        assert secret not in ok.text and secret not in ok.headers["location"]
    assert again.status_code == 409


async def test_manifest_start_needs_a_super_admin(monkeypatch):
    from app.api.routes import integrations as integrations_routes

    class Subject:
        is_super_admin = False
        email = "user@example.com"
        name = id = "user"

    monkeypatch.setattr(integrations_routes, "get_current_subject", lambda: Subject())
    integ, _ = _manifest_integration()
    app = create_app()
    app.state.container = _container(integ)
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        resp = await c.post("/api/v1/integrations/github/manifest", json={})
    assert resp.status_code == 403


def test_the_callback_is_reachable_without_a_bearer_token():
    from app.api.middleware.auth import _UNPROTECTED_PATHS

    assert "/api/v1/integrations/github/manifest/callback" in _UNPROTECTED_PATHS
    assert "/api/v1/integrations/github/manifest" not in _UNPROTECTED_PATHS
