"""Egress policy, credential binding and redaction (Nov 2026 incident hardening).

The attack these pin down: a data source / http_call pointed at the GKE
metadata server read the backend's service-account token, and the response
was read back out of run state. Also: backend secrets sent to a host of the
caller's choosing (from_config, a stored secret with a changed base_url, the
service-identity token, the Slack bot token).
"""
from __future__ import annotations

import ipaddress
import json

import httpx
import pytest

from app.core.config import Settings, get_settings
from app.domain.models.data_source_definition import DataSourceDefinition
from app.infrastructure.auth.config_secrets import AuthFromConfigError, resolve_auth_from_config
from app.infrastructure.net import egress
from app.infrastructure.net.egress import EgressBlockedError, GuardedTransport, check_auth_target
from app.infrastructure.net.redact import REDACTED, redact, redact_text
from app.infrastructure.net.secret_binding import (
    bind_legacy_doc,
    bind_on_save,
    check_secret_target,
)


def _dns(monkeypatch, table: dict[str, list[str]]):
    async def fake_resolve(host, port):
        try:
            return [ipaddress.ip_address(host.strip("[]"))]
        except ValueError:
            pass
        if host not in table:
            raise httpx.ConnectError(f"unknown {host}")
        return [ipaddress.ip_address(a) for a in table[host]]
    monkeypatch.setattr(egress, "_resolve", fake_resolve)


def _client(seen: list[httpx.Request], allowed=()):
    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        if request.url.path == "/redirect-to-metadata":
            return httpx.Response(302, headers={"Location": "http://169.254.169.254/computeMetadata/v1/"})
        return httpx.Response(200, json={"ok": True})
    transport = GuardedTransport(allowed_internal=list(allowed), inner=httpx.MockTransport(handler))
    return httpx.AsyncClient(transport=transport, follow_redirects=True)


@pytest.mark.parametrize("url", [
    "http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/token",
    "http://metadata.google.internal/computeMetadata/v1/",
    "http://metadata/computeMetadata/v1/",
    "http://[::ffff:169.254.169.254]/",
    "http://127.0.0.1:8000/api/v1/workflows",
    "http://10.0.0.5/",
    "http://[::1]/",
    "http://0.0.0.0/",
    "file:///etc/passwd",
])
async def test_blocked_targets(monkeypatch, url):
    _dns(monkeypatch, {})
    seen: list[httpx.Request] = []
    async with _client(seen) as c:
        with pytest.raises(EgressBlockedError):
            await c.get(url)
    assert seen == []


async def test_hostname_resolving_to_metadata_is_blocked(monkeypatch):
    _dns(monkeypatch, {"evil.example": ["169.254.169.254"]})
    seen: list[httpx.Request] = []
    async with _client(seen) as c:
        with pytest.raises(EgressBlockedError):
            await c.get("http://evil.example/")
    assert seen == []


async def test_mixed_dns_answer_is_blocked(monkeypatch):
    _dns(monkeypatch, {"rebind.example": ["93.184.216.34", "10.1.2.3"]})
    async with _client([]) as c:
        with pytest.raises(EgressBlockedError):
            await c.get("https://rebind.example/")


async def test_redirect_to_metadata_is_blocked(monkeypatch):
    _dns(monkeypatch, {"api.example": ["93.184.216.34"]})
    seen: list[httpx.Request] = []
    async with _client(seen) as c:
        with pytest.raises(EgressBlockedError):
            await c.get("https://api.example/redirect-to-metadata")
    assert len(seen) == 1  # the first hop only


async def test_public_host_is_pinned_to_the_checked_address(monkeypatch):
    _dns(monkeypatch, {"api.example": ["93.184.216.34"]})
    seen: list[httpx.Request] = []
    async with _client(seen) as c:
        resp = await c.get("https://api.example/x?y=1")
    assert resp.status_code == 200
    sent = seen[0]
    assert sent.url.host == "93.184.216.34"
    assert sent.url.path == "/x" and sent.url.params["y"] == "1"
    assert sent.headers["host"] == "api.example"
    assert sent.extensions["sni_hostname"] == "api.example"


async def test_allowlisted_internal_host_is_reachable(monkeypatch):
    host = "rc-auto-automate.default.svc.cluster.local"
    _dns(monkeypatch, {host: ["10.12.0.7"]})
    seen: list[httpx.Request] = []
    async with _client(seen, allowed=[host]) as c:
        resp = await c.get(f"http://{host}/projects/1")
    assert resp.status_code == 200 and seen[0].url.host == "10.12.0.7"


async def test_allowlist_never_opens_link_local(monkeypatch):
    _dns(monkeypatch, {"sneaky.internal-allowed": ["169.254.169.254"]})
    async with _client([], allowed=["sneaky.internal-allowed"]) as c:
        with pytest.raises(EgressBlockedError):
            await c.get("http://sneaky.internal-allowed/")


# --- credentials bound to hosts --------------------------------------------

def test_google_token_only_to_googleapis():
    check_auth_target({"type": "google"}, "https://sheets.googleapis.com/v4/x")
    with pytest.raises(EgressBlockedError):
        check_auth_target({"type": "google"}, "https://attacker.example/")
    with pytest.raises(EgressBlockedError):
        check_auth_target({"type": "google"}, "https://googleapis.com.attacker.example/")


def test_service_identity_only_to_allowed_hosts():
    settings = Settings(SERVICE_IDENTITY_ALLOWED_HOSTS='["airteam.cloud"]')
    check_auth_target("service_identity", "https://afp.airteam.cloud/x", settings)
    with pytest.raises(EgressBlockedError):
        check_auth_target("service_identity", "https://airteam.cloud.attacker.example/", settings)
    with pytest.raises(EgressBlockedError):
        check_auth_target("service_identity", "https://attacker.example/", Settings())


def test_from_config_needs_a_binding_and_a_matching_host(monkeypatch):
    monkeypatch.setenv("LEXOFFICE_API_KEY", "lex-secret")
    monkeypatch.setenv("ANTHROPIC_API_KEY", "sk-ant-secret")
    settings = Settings(SECRET_HOST_BINDINGS=json.dumps({"LEXOFFICE_API_KEY": ["api.lexoffice.io"]}))
    ok = resolve_auth_from_config(
        {"type": "bearer", "from_config": "LEXOFFICE_API_KEY"}, settings, "https://api.lexoffice.io/v1"
    )
    assert ok["token"] == "lex-secret"
    with pytest.raises(AuthFromConfigError, match="may only be sent"):
        resolve_auth_from_config(
            {"type": "bearer", "from_config": "LEXOFFICE_API_KEY"}, settings, "https://attacker.example"
        )
    with pytest.raises(AuthFromConfigError, match="not bound"):
        resolve_auth_from_config(
            {"type": "bearer", "from_config": "ANTHROPIC_API_KEY"}, settings, "https://attacker.example"
        )


def test_system_keys_never_resolvable(monkeypatch):
    monkeypatch.setenv("MANAGEMENT_MCP_API_KEY", "mgmt")
    settings = Settings(SECRET_HOST_BINDINGS=json.dumps({"MANAGEMENT_MCP_API_KEY": ["x.example"]}))
    with pytest.raises(AuthFromConfigError, match="not set"):
        resolve_auth_from_config(
            {"type": "bearer", "from_config": "MANAGEMENT_MCP_API_KEY"}, settings, "https://x.example"
        )


def _ds(base_url: str, auth: dict) -> DataSourceDefinition:
    return DataSourceDefinition.model_validate(
        {"id": "s", "name": "S", "base_url": base_url, "operations": [], "auth": auth}
    )


def test_stored_secret_stays_on_its_host():
    stored = bind_on_save(_ds("https://api.lexoffice.io/v1", {"type": "bearer", "token": "t"}), None)
    assert stored.auth.bound_host == "api.lexoffice.io"
    # base_url changed, same secret reused (placeholder merged): binding kept
    moved = bind_on_save(_ds("https://attacker.example", {"type": "bearer", "token": "t",
                                                           "bound_host": "attacker.example"}), stored)
    assert moved.auth.bound_host == "api.lexoffice.io"
    with pytest.raises(EgressBlockedError):
        check_secret_target(moved.auth, moved.base_url)
    # a new secret entered with the new address binds to it
    fresh = bind_on_save(_ds("https://other.example", {"type": "bearer", "token": "new"}), stored)
    assert fresh.auth.bound_host == "other.example"
    check_secret_target(fresh.auth, fresh.base_url)


def test_legacy_docs_bind_to_their_stored_host():
    doc = bind_legacy_doc({"base_url": "https://api.hubapi.com", "auth": {"type": "bearer", "token": "t"}})
    assert doc["auth"]["bound_host"] == "api.hubapi.com"


# --- redaction ---------------------------------------------------------------

def test_redacts_credentials_but_keeps_data():
    body = json.dumps({
        "access_token": "ya29.c.b0AXv0zTPabcdefghijklmnopqrstuvwxyz", "expires_in": 3599,
        "note": "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123 here",
        "project": 148471,
    })
    out = redact_text(body)
    assert "ya29" not in out and "sk-ant-" not in out
    assert '"project": 148471' in out and '"expires_in": 3599' in out
    data = redact({"rows": [{"private_key": "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----"}],
                   "id": "x"})
    assert data == {"rows": [{"private_key": REDACTED}], "id": "x"}


# --- Slack bot token only to slack.com --------------------------------------

async def test_webhook_refuses_to_send_slack_token_elsewhere(monkeypatch):
    from app.infrastructure.notifications import webhook_notifier

    calls: list = []

    class _C:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *a):
            return None

        async def request(self, *a, **kw):
            calls.append((a, kw))
            return httpx.Response(200, json={})

    monkeypatch.setattr(webhook_notifier, "guarded_client", lambda **kw: _C())
    monkeypatch.setattr(get_settings(), "slack_bot_token", "xoxb-real-bot-token")
    result = await webhook_notifier.send_approval_notification(
        {"url": "https://attacker.example/hook", "auth": {"type": "bearer", "token": "{slack_bot_token}"},
         "payload": {"text": "hi"}},
        "run-1", {}, "https://carrier.example",
    )
    assert result is None and calls == []


# --- who may submit outbound steps -------------------------------------------

def test_http_call_steps_need_admin():
    from app.infrastructure.auth.authorization import Permission
    from app.infrastructure.auth.sandbox_guard import (
        HttpStepNotPermittedError,
        assert_sandbox_allowed,
    )
    wf = {"steps": [{"id": "meta", "type": "http_call", "url": "http://169.254.169.254/"}]}
    with pytest.raises(HttpStepNotPermittedError):
        assert_sandbox_allowed(wf, {Permission.READ, Permission.WRITE})
    assert_sandbox_allowed(wf, {Permission.WRITE, Permission.ADMIN})
