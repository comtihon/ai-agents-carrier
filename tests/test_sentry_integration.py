"""Sentry integration: secret storage, webhook trigger with dedup, sentry step."""
from __future__ import annotations

import asyncio
import hashlib
import hmac
import json
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
from httpx import ASGITransport, AsyncClient
from langchain_core.language_models.fake_chat_models import FakeMessagesListChatModel
from langchain_core.messages import AIMessage

import app.core.container as container_module
from app.api.app import create_app
from app.core.config import Settings
from app.core.container import ApplicationContainer
from app.domain.models.workflow_definition import WorkflowDefinition
from app.infrastructure.config.graph_loader import YamlGraphRegistry
from app.infrastructure.integrations.openhands import OpenHandsAdapter
from app.infrastructure.orchestration.yaml_graph import YamlGraphRunner
from app.infrastructure.persistence.mongo import MongoGraphRunRepository
from app.infrastructure.sentry import trigger as st
from app.infrastructure.sentry.client import SentryClient
from app.infrastructure.sentry.integration import SentryConfigError, SentryIntegration
from app.infrastructure.sentry.store import InMemorySentryDedupStore, InMemorySentrySettingsStore
from app.infrastructure.tools.mcp_client import McpToolsProvider

SECRET = "whsec-client-secret"
TOKEN = "sntrys_token_value"


# ── fake KMS: reversible, but only with the same key and AAD ────────────────

def _fake_kms():
    calls: list[tuple[str, bytes]] = []

    async def encrypt(key: str, data: bytes, aad: bytes) -> bytes:
        calls.append(("enc", aad))
        return json.dumps({"k": key, "aad": aad.decode(), "d": data[::-1].decode()}).encode()

    async def decrypt(key: str, data: bytes, aad: bytes) -> bytes:
        calls.append(("dec", aad))
        blob = json.loads(data)
        if blob["k"] != key or blob["aad"] != aad.decode():
            raise PermissionError("bad aad")
        return blob["d"][::-1].encode()

    return encrypt, decrypt, calls


def _settings(**kw) -> Settings:
    base = dict(mcp_datasources_enabled=False, SENTRY_AUTH_TOKEN="", SENTRY_CLIENT_SECRET="")
    base.update(kw)
    return Settings(**base)


def _integration(settings=None, **kw) -> tuple[SentryIntegration, InMemorySentrySettingsStore]:
    enc, dec, _ = _fake_kms()
    store = InMemorySentrySettingsStore()
    integ = SentryIntegration(
        settings or _settings(SENTRY_SECRET_KMS_KEY="projects/p/locations/l/keyRings/r/cryptoKeys/k"),
        store, encrypt=enc, decrypt=dec, **kw,
    )
    return integ, store


# ── secret storage ───────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_typed_secrets_are_stored_encrypted_never_plaintext():
    integ, store = _integration()
    await integ.save(
        {"url": "https://de.sentry.io", "org": "acme",
         "auth_token": {"value": TOKEN}, "client_secret": {"value": SECRET}},
        actor="admin",
    )
    raw = json.dumps(store.doc, default=str)
    assert TOKEN not in raw and SECRET not in raw
    assert store.doc["auth_token"]["secret_enc"].startswith("kms1:")
    cfg = await integ.config()
    assert (cfg.source, cfg.url, cfg.org, cfg.auth_token, cfg.client_secret) == (
        "ui", "https://de.sentry.io", "acme", TOKEN, SECRET,
    )


@pytest.mark.asyncio
async def test_typed_secret_refused_without_kms_key():
    integ, store = _integration(_settings())
    with pytest.raises(SentryConfigError, match="KMS"):
        await integ.save({"org": "acme", "auth_token": {"value": TOKEN}}, actor=None)
    assert store.doc is None


@pytest.mark.asyncio
async def test_ciphertext_is_bound_to_field_and_host():
    integ, store = _integration()
    await integ.save({"org": "acme", "auth_token": {"value": TOKEN}, "client_secret": {"value": SECRET}}, actor=None)
    # Swapping the two ciphertexts in the database yields nothing usable.
    store.doc["auth_token"], store.doc["client_secret"] = store.doc["client_secret"], store.doc["auth_token"]
    integ.invalidate()
    assert (await integ.status())["status"] == "unavailable"
    # Pointing the stored token at another host via the API needs it re-entered.
    integ2, _ = _integration()
    await integ2.save({"org": "acme", "auth_token": {"value": TOKEN}}, actor=None)
    with pytest.raises(SentryConfigError, match="re-enter"):
        await integ2.save({"url": "https://evil.example.com"}, actor=None)


@pytest.mark.asyncio
async def test_describe_never_returns_secret_values():
    integ, _ = _integration(client_factory=lambda cfg: _ok_client())
    await integ.save({"org": "acme", "auth_token": {"value": TOKEN}, "client_secret": {"value": SECRET}}, actor="me")
    view = await integ.describe(webhook_url="https://carrier/api/v1/sentry/webhook")
    dumped = json.dumps(view)
    assert TOKEN not in dumped and SECRET not in dumped
    assert view["auth_token"] == "encrypted" and view["client_secret"] == "encrypted"
    assert view["configured"] and view["editable"] and view["source"] == "ui"
    assert view["status"] == "ok"


KMS = "projects/p/locations/l/keyRings/r/cryptoKeys/k"


def _env_settings(**kw) -> Settings:
    return _settings(
        SENTRY_AUTH_TOKEN=TOKEN, SENTRY_ORG="acme", SENTRY_CLIENT_SECRET=SECRET,
        SENTRY_URL="https://de.sentry.io", SENTRY_SECRET_KMS_KEY=KMS, **kw,
    )


@pytest.mark.asyncio
async def test_env_configuration_is_shown_without_secrets():
    integ, store = _integration(_env_settings(), client_factory=lambda cfg: _ok_client())
    cfg = await integ.config()
    assert cfg.source == "env" and cfg.auth_token == TOKEN
    view = await integ.describe(webhook_url="u")
    assert view["source"] == "env" and view["env_configured"] and view["editable"]
    assert (view["url"], view["org"]) == ("https://de.sentry.io", "acme")
    assert view["auth_token"] == "deployment" and view["client_secret"] == "deployment"
    assert TOKEN not in json.dumps(view) and SECRET not in json.dumps(view)
    assert store.doc is None


@pytest.mark.asyncio
async def test_ui_override_wins_over_env_and_delete_reverts():
    integ, store = _integration(_env_settings())
    await integ.save(
        {"org": "other", "auth_token": {"value": "ui-token"}, "client_secret": {"value": "ui-secret"}},
        actor="admin",
    )
    cfg = await integ.config()
    # Non-secret values not given start from the deployment's.
    assert (cfg.source, cfg.url, cfg.org, cfg.auth_token, cfg.client_secret) == (
        "ui", "https://de.sentry.io", "other", "ui-token", "ui-secret",
    )
    view = await integ.describe(webhook_url="u")
    assert view["source"] == "ui" and view["env_configured"] and view["auth_token"] == "encrypted"
    # The deployment's secrets were never copied into the stored document.
    raw = json.dumps(store.doc, default=str)
    assert TOKEN not in raw and SECRET not in raw and "ui-token" not in raw
    await integ.delete()
    cfg = await integ.config()
    assert cfg.source == "env" and cfg.org == "acme" and cfg.auth_token == TOKEN


@pytest.mark.asyncio
async def test_overriding_env_needs_every_deployment_secret_reentered():
    integ, store = _integration(_env_settings())
    with pytest.raises(SentryConfigError, match="client secret") as exc:
        await integ.save({"org": "other", "auth_token": {"value": "x"}}, actor=None)
    assert exc.value.status_code == 422 and store.doc is None
    with pytest.raises(SentryConfigError, match="auth token"):
        await integ.save({"org": "other"}, actor=None)
    # Explicitly clearing a secret is a choice, not a copy.
    await integ.save({"auth_token": {"value": "x"}, "client_secret": {}}, actor=None)
    assert "client_secret" not in store.doc
    # Once an override exists, a partial update keeps its stored secrets.
    await integ.save({"org": "third"}, actor=None)
    assert (await integ.config()).auth_token == "x"


@pytest.mark.asyncio
async def test_broken_override_does_not_fall_back_to_env():
    integ, store = _integration(_env_settings())
    await integ.save({"auth_token": {"value": "x"}, "client_secret": {"value": "y"}}, actor=None)
    store.doc["auth_token"]["secret_enc"] = "kms1:AAAA"
    integ.invalidate()
    assert (await integ.status())["status"] == "unavailable"
    assert not await integ.verify_signature(b"{}", hmac.new(SECRET.encode(), b"{}", hashlib.sha256).hexdigest())


def test_env_secrets_are_never_forwarded_to_agents():
    s = _settings(SENTRY_AUTH_TOKEN=TOKEN, SENTRY_CLIENT_SECRET=SECRET)
    names = s.forwardable_config_names()
    assert "SENTRY_AUTH_TOKEN" not in names and "SENTRY_CLIENT_SECRET" not in names


@pytest.mark.asyncio
async def test_signature_verification():
    integ, _ = _integration()
    await integ.save({"org": "acme", "auth_token": {"value": TOKEN}, "client_secret": {"value": SECRET}}, actor=None)
    body = b'{"action":"created"}'
    good = hmac.new(SECRET.encode(), body, hashlib.sha256).hexdigest()
    assert await integ.verify_signature(body, good)
    assert not await integ.verify_signature(body, "0" * 64)
    assert not await integ.verify_signature(body + b" ", good)
    assert not await integ.verify_signature(body, None)


@pytest.mark.asyncio
async def test_status_not_configured_and_token_rejected():
    integ, _ = _integration()
    assert (await integ.status())["status"] == "not_configured"

    def rejecting(cfg):
        return SentryClient(cfg.url, cfg.org, cfg.auth_token,
                            transport=httpx.MockTransport(lambda r: httpx.Response(401, json={})))

    integ2, _ = _integration(client_factory=rejecting)
    await integ2.save({"org": "acme", "auth_token": {"value": TOKEN}}, actor=None)
    st_ = await integ2.status()
    assert st_["status"] == "unavailable" and "rejected" in st_["detail"]


# ── trigger matching ─────────────────────────────────────────────────────────

def _issue_payload(action="created", issue_id="4711", project="backend", level="error"):
    return {
        "action": action,
        "data": {"issue": {
            "id": issue_id, "shortId": "BACKEND-1A", "title": "ZeroDivisionError", "culprit": "app.views",
            "level": level, "status": "unresolved", "project": {"id": "9", "slug": project},
            "permalink": "https://acme.sentry.io/issues/4711/",
        }},
    }


def test_normalize_issue_and_event_alert():
    issue = st.normalize("issue", _issue_payload())
    assert issue["issue_id"] == "4711" and issue["short_id"] == "BACKEND-1A" and issue["project"] == "backend"
    alert = st.normalize("event_alert", {"action": "triggered", "data": {
        "event": {"issue_id": 77, "title": "boom", "level": "fatal", "project": 9, "environment": "prod"},
        "triggered_rule": "High volume"}})
    assert alert["issue_id"] == "77" and alert["project_id"] == "9" and alert["triggered_rule"] == "High volume"
    assert st.normalize("installation", {"action": "created"}) is None


def test_matches_filters():
    issue = st.normalize("issue", _issue_payload())
    assert st.matches({}, issue)  # default: created
    assert not st.matches({"actions": ["unresolved"]}, issue)
    assert st.matches({"projects": ["frontend", "backend"]}, issue)
    assert st.matches({"projects": "9"}, issue)
    assert not st.matches({"projects": ["frontend"]}, issue)
    assert st.matches({"levels": ["error", "fatal"]}, issue)
    assert not st.matches({"levels": ["fatal"]}, issue)
    archived = st.normalize("issue", _issue_payload(action="archived"))
    assert st.matches({"actions": ["ignored"]}, archived)


# ── webhook → runs, with dedup ───────────────────────────────────────────────

_STEPS = [
    {"id": "trigger", "type": "sentry_trigger", "actions": ["created", "unresolved"], "projects": ["backend"]},
    {"id": "fix", "type": "llm", "output_key": "answer", "user_template": "{sentry_issue.title}"},
]


def _container(integ: SentryIntegration, steps=None) -> ApplicationContainer:
    steps = steps or _STEPS
    repo = AsyncMock(spec=MongoGraphRunRepository)
    backend = MagicMock()
    backend.get = AsyncMock(return_value=WorkflowDefinition(id="wf", name="wf", steps=list(steps)))
    registered = MagicMock()
    registered.steps = steps
    mcp = MagicMock(spec=McpToolsProvider)
    mcp.get_tool = MagicMock(return_value=None)
    c = ApplicationContainer(
        settings=_settings(),
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=mcp,
        yaml_graph_registry=YamlGraphRegistry({"wf": registered}),
        mongo_provider=MagicMock(),
        run_repository=repo,
        openhands=MagicMock(spec=OpenHandsAdapter),
        workflow_backend=backend,
        sentry=integ,
        sentry_dedup=InMemorySentryDedupStore(),
    )
    return c


@pytest.fixture
def no_execution(monkeypatch):
    started = []

    async def fake_stream(runner, run, repo, initial_state, base_url=None):
        started.append((run, initial_state, runner))
        run.status = "completed"

    monkeypatch.setattr(container_module, "stream_graph_to_pause", fake_stream)
    return started


async def _post(container, payload, *, resource="issue", secret=SECRET, request_id=None):
    body = json.dumps(payload).encode()
    headers = {
        "Content-Type": "application/json",
        "Sentry-Hook-Resource": resource,
        "Sentry-Hook-Signature": hmac.new(secret.encode(), body, hashlib.sha256).hexdigest(),
    }
    if request_id:
        headers["Request-ID"] = request_id
    app = create_app()
    app.state.container = container
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as c:
        resp = await c.post("/api/v1/sentry/webhook", content=body, headers=headers)
    await asyncio.sleep(0)
    return resp


async def _configured() -> SentryIntegration:
    integ, _ = _integration()
    await integ.save({"org": "acme", "auth_token": {"value": TOKEN}, "client_secret": {"value": SECRET}}, actor=None)
    return integ


@pytest.mark.asyncio
async def test_webhook_starts_one_run_and_dedups_the_issue(no_execution):
    c = _container(await _configured())
    r1 = await _post(c, _issue_payload())
    assert r1.status_code == 202 and r1.json()["runs"] == 1
    run, initial, runner = no_execution[0]
    assert initial["trigger_payload"]["issue_id"] == "4711"
    assert run.user_request.startswith("Sentry created BACKEND-1A")
    assert runner._sentry is c.sentry

    # The regression of the same issue inside the window is suppressed.
    r2 = await _post(c, _issue_payload(action="unresolved"))
    assert r2.json() == {"runs": 0, "duplicates": 1, "unmatched": 0}
    # Another issue still runs.
    r3 = await _post(c, _issue_payload(issue_id="4712"))
    assert r3.json()["runs"] == 1


@pytest.mark.asyncio
async def test_webhook_window_zero_disables_dedup(no_execution):
    steps = [{"id": "trigger", "type": "sentry_trigger", "dedup_window_seconds": 0}]
    c = _container(await _configured(), steps)
    assert (await _post(c, _issue_payload())).json()["runs"] == 1
    assert (await _post(c, _issue_payload())).json()["runs"] == 1


@pytest.mark.asyncio
async def test_webhook_unmatched_and_bad_signature(no_execution):
    c = _container(await _configured())
    assert (await _post(c, _issue_payload(project="frontend"))).json()["unmatched"] == 1
    assert (await _post(c, _issue_payload(), secret="wrong")).status_code == 401
    assert (await _post(c, {"action": "created"}, resource="installation")).json()["runs"] == 0
    assert no_execution == []


@pytest.mark.asyncio
async def test_webhook_refused_when_not_configured():
    integ, _ = _integration()
    c = _container(integ)
    assert (await _post(c, _issue_payload())).status_code == 401


@pytest.mark.asyncio
async def test_failed_run_save_releases_the_claim(no_execution):
    c = _container(await _configured())
    c.run_repository.create = AsyncMock(side_effect=RuntimeError("mongo down"))
    assert (await _post(c, _issue_payload())).json()["runs"] == 0
    c.run_repository.create = AsyncMock()
    assert (await _post(c, _issue_payload())).json()["runs"] == 1


# ── settings API ─────────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_settings_api_round_trip_and_health():
    integ, store = _integration(client_factory=lambda cfg: _ok_client())
    c = _container(integ)
    app = create_app()
    app.state.container = c
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as client:
        assert (await client.get("/health/sentry")).json()["status"] == "not_configured"
        resp = await client.put("/api/v1/integrations/sentry", json={
            "org": "acme", "auth_token": {"value": TOKEN}, "client_secret": {"value": SECRET}})
        assert resp.status_code == 200, resp.text
        assert TOKEN not in resp.text and SECRET not in resp.text
        body = resp.json()
        assert body["status"] == "ok" and body["webhook_url"].endswith("/api/v1/sentry/webhook")
        assert (await client.get("/health/sentry")).json() == {"status": "ok", "detail": None}
        bad = await client.put("/api/v1/integrations/sentry", json={"org": "Not A Slug!"})
        assert bad.status_code == 422
        assert (await client.delete("/api/v1/integrations/sentry")).status_code == 204
        assert store.doc is None


# ── the sentry action step ───────────────────────────────────────────────────

def _ok_client(calls=None):
    def handler(request: httpx.Request) -> httpx.Response:
        if calls is not None:
            calls.append((request.method, request.url.path, json.loads(request.content or b"{}")))
        if request.url.path.endswith("/events/latest/"):
            return httpx.Response(200, json={"eventID": "e1"})
        return httpx.Response(200, json={"id": "4711", "status": "resolved"})

    return SentryClient("https://sentry.io", "acme", TOKEN, transport=httpx.MockTransport(handler))


def _runner(step: dict, integ) -> YamlGraphRunner:
    runner = YamlGraphRunner(
        {"id": "wf", "steps": [step]},
        llm=FakeMessagesListChatModel(responses=[AIMessage(content="x")]),
        mcp_tools_provider=MagicMock(spec=McpToolsProvider),
    )
    runner._sentry = integ
    return runner


async def _run_step(step: dict, integ, state: dict) -> dict:
    node = _runner(step, integ)._sentry_node(step)
    return await node(state)


@pytest.mark.asyncio
async def test_sentry_step_operations():
    calls: list = []
    integ, _ = _integration(client_factory=lambda cfg: _ok_client(calls))
    await integ.save({"org": "acme", "auth_token": {"value": TOKEN}}, actor=None)
    state = {"sentry_issue": {"issue_id": "4711"}, "pr": {"url": "https://github.com/acme/app/pull/5"}}

    out = await _run_step({"id": "s", "type": "sentry", "operation": "update_status", "status": "resolvedInNextRelease"}, integ, state)
    assert out["s"]["ok"] and calls[-1] == ("PUT", "/api/0/organizations/acme/issues/4711/", {"status": "resolvedInNextRelease"})

    await _run_step({"id": "s", "type": "sentry", "operation": "link_pr", "pr_url": "{pr.url}", "status": "resolved"}, integ, state)
    assert calls[-2][1].endswith("/issues/4711/comments/") and "pull/5" in calls[-2][2]["text"]
    assert calls[-1][2] == {"status": "resolved"}

    await _run_step({"id": "s", "type": "sentry", "operation": "assign", "assignee": "team:3"}, integ, state)
    assert calls[-1][2] == {"assignedTo": "team:3"}

    out = await _run_step({"id": "ev", "type": "sentry", "operation": "get_latest_event", "output_key": "event"}, integ, state)
    assert out["event"]["result"] == {"eventID": "e1"}


@pytest.mark.asyncio
async def test_sentry_step_rejects_path_injection_and_bad_status():
    integ, _ = _integration(client_factory=lambda cfg: _ok_client())
    await integ.save({"org": "acme", "auth_token": {"value": TOKEN}}, actor=None)
    with pytest.raises(ValueError, match="invalid Sentry issue id"):
        await _run_step({"id": "s", "type": "sentry", "operation": "get_issue", "issue_id": "../../projects"}, integ, {})
    with pytest.raises(ValueError, match="unknown Sentry issue status"):
        await _run_step({"id": "s", "type": "sentry", "operation": "update_status", "status": "deleted",
                         "issue_id": "1"}, integ, {})
    out = await _run_step({"id": "s", "type": "sentry", "operation": "comment", "issue_id": "1", "text": "",
                           "ignore_errors": True}, integ, {})
    assert out["s"]["ok"] is False


@pytest.mark.asyncio
async def test_sentry_step_without_integration_fails_clearly():
    with pytest.raises(ValueError, match="not configured"):
        await _run_step({"id": "s", "type": "sentry", "operation": "get_issue", "issue_id": "1"}, None, {})


def test_unknown_operation_rejected_at_build_time():
    with pytest.raises(ValueError, match="unknown sentry operation"):
        _runner({"id": "s", "type": "sentry", "operation": "delete_everything"}, None)._sentry_node(
            {"id": "s", "type": "sentry", "operation": "delete_everything"})
