"""GitHub integration: settings and secrets, signature, connection test,
installation flow and sync, installation tokens."""
from __future__ import annotations

import hashlib
import hmac
import json
import logging
from urllib.parse import parse_qs, urlparse

import httpx
import jwt
import pytest
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa

from app.infrastructure.github.client import GitHubRestClient
from app.infrastructure.integration_settings import IntegrationConfigError
from app.infrastructure.integrations.github_app import GitHubAppError, GitHubAppTokenProvider, pem_signer
from app.infrastructure.net.secret_mask import get_secret_masker
from tests.github_fakes import (
    CLIENT_SECRET, KMS, KMS_VERSION, WEBHOOK_SECRET, FakeAppApi, configured, integration, settings,
)

_RSA = rsa.generate_private_key(public_exponent=65537, key_size=2048)
PEM = _RSA.private_bytes(
    serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption(),
).decode()


def _sig(body: bytes, secret: str = WEBHOOK_SECRET) -> str:
    return "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()


# ── settings and secrets ─────────────────────────────────────────────────────

async def test_typed_secrets_are_stored_encrypted_and_never_described():
    integ, _, _ = integration()
    await integ.save({
        "app_id": "1234", "app_slug": "carrier-test",
        "private_key": {"value": PEM}, "webhook_secret": {"value": WEBHOOK_SECRET},
        "client_id": "Iv1.abc", "client_secret": {"value": CLIENT_SECRET},
    }, actor="admin")
    raw = json.dumps(integ._store.doc, default=str)
    for secret in (PEM.splitlines()[1], WEBHOOK_SECRET, CLIENT_SECRET):
        assert secret not in raw
    assert integ._store.doc["private_key"]["secret_enc"].startswith("kms1:")
    cfg = await integ.config()
    assert (cfg.source, cfg.app_id, cfg.private_key, cfg.webhook_secret, cfg.client_secret) == (
        "ui", "1234", PEM.strip(), WEBHOOK_SECRET, CLIENT_SECRET,
    )
    view = await integ.describe(webhook_url="https://c/events", setup_url="https://c/setup")
    dumped = json.dumps(view)
    assert WEBHOOK_SECRET not in dumped and CLIENT_SECRET not in dumped and "PRIVATE KEY" not in dumped
    assert view["private_key"] == view["webhook_secret"] == "encrypted"
    assert view["can_install"] and view["status"] == "ok" and view["source"] == "ui"


async def test_malformed_private_key_and_missing_key_are_refused():
    integ, _, _ = integration()
    with pytest.raises(IntegrationConfigError, match="PEM"):
        await integ.save({"app_id": "1234", "private_key": {"value": "not a key"}}, actor=None)
    with pytest.raises(IntegrationConfigError, match="KMS key version or its private key"):
        await integ.save({"app_id": "1234"}, actor=None)
    with pytest.raises(IntegrationConfigError, match="App ID"):
        await integ.save({"app_id": "abc", "kms_key_version": KMS_VERSION}, actor=None)
    assert integ._store.doc is None


async def test_typed_secret_refused_without_kms_key():
    integ, _, _ = integration(settings())
    with pytest.raises(IntegrationConfigError, match="KMS"):
        await integ.save({"app_id": "1", "kms_key_version": KMS_VERSION, "webhook_secret": {"value": "x"}}, actor=None)


def _env_settings():
    return settings(GITHUB_APP_ID="777", GITHUB_APP_SLUG="env-app", GITHUB_APP_KMS_KEY_VERSION=KMS_VERSION,
                    GITHUB_APP_WEBHOOK_SECRET=WEBHOOK_SECRET, GITHUB_SECRET_KMS_KEY=KMS)


async def test_ui_override_wins_over_deployment_and_delete_reverts():
    integ, _, _ = integration(_env_settings())
    cfg = await integ.config()
    assert (cfg.source, cfg.app_id, cfg.webhook_secret) == ("env", "777", WEBHOOK_SECRET)
    view = await integ.describe(webhook_url="u", setup_url="s")
    assert view["webhook_secret"] == "deployment" and WEBHOOK_SECRET not in json.dumps(view)
    # Overriding needs the deployment's secrets entered again: never copied.
    with pytest.raises(IntegrationConfigError, match="webhook secret"):
        await integ.save({"app_id": "888"}, actor=None)
    await integ.save({"app_id": "888", "webhook_secret": {"value": "ui-secret"}}, actor=None)
    cfg = await integ.config()
    assert (cfg.source, cfg.app_id, cfg.app_slug, cfg.webhook_secret) == ("ui", "888", "env-app", "ui-secret")
    assert WEBHOOK_SECRET not in json.dumps(integ._store.doc, default=str)
    await integ.delete()
    assert (await integ.config()).source == "env"


def test_github_secrets_are_never_forwarded_to_agents():
    s = settings(GITHUB_APP_PRIVATE_KEY="k", GITHUB_APP_WEBHOOK_SECRET="w", GITHUB_APP_CLIENT_SECRET="c")
    names = s.forwardable_config_names()
    assert not {"GITHUB_APP_PRIVATE_KEY", "GITHUB_APP_WEBHOOK_SECRET", "GITHUB_APP_CLIENT_SECRET"} & set(names)


# ── signature ────────────────────────────────────────────────────────────────

async def test_signature_verification_is_hmac_sha256_with_prefix():
    integ, _, _ = await configured()
    body = b'{"action":"completed"}'
    assert await integ.verify_signature(body, _sig(body))
    assert not await integ.verify_signature(body, _sig(body, "other-secret"))
    assert not await integ.verify_signature(body + b" ", _sig(body))
    assert not await integ.verify_signature(body, _sig(body).removeprefix("sha256="))  # bare hex: no
    assert not await integ.verify_signature(body, "sha1=" + hmac.new(WEBHOOK_SECRET.encode(), body, hashlib.sha1).hexdigest())
    assert not await integ.verify_signature(body, None)


async def test_no_webhook_secret_refuses_every_event():
    integ, _, _ = integration()
    await integ.save({"app_id": "1234", "kms_key_version": KMS_VERSION}, actor=None)
    body = b"{}"
    assert not await integ.verify_signature(body, _sig(body, ""))
    assert "no webhook secret" in (await integ.test_connection())["detail"]


# ── connection test ──────────────────────────────────────────────────────────

async def test_connection_test_reads_app_and_installations():
    integ, _, _ = await configured()
    result = await integ.test_connection()
    assert result["status"] == "ok" and "carrier-test" in result["detail"] and "1 installation" in result["detail"]
    rejected, _, _ = await configured(app_api=FakeAppApi(status=401))
    result = await rejected.test_connection()
    assert result["status"] == "unavailable" and "JWT" in result["detail"]
    blank, _, _ = integration()
    assert (await blank.status())["status"] == "not_configured"


# ── installation flow ────────────────────────────────────────────────────────

async def _state_of(integ) -> str:
    url = await integ.install_url(actor="admin@example.com")
    parsed = urlparse(url)
    assert parsed.netloc == "github.com" and parsed.path == "/apps/carrier-test/installations/new"
    return parse_qs(parsed.query)["state"][0]


async def test_install_and_setup_callback_store_the_installation():
    integ, _, _ = integration()
    await integ.save({"app_id": "1234", "app_slug": "carrier-test", "kms_key_version": KMS_VERSION,
                      "webhook_secret": {"value": WEBHOOK_SECRET}}, actor=None)
    state = await _state_of(integ)
    result = await integ.complete_setup(installation_id="42", setup_action="install", state=state)
    assert result["status"] == "installed"
    stored = await integ.installations.get(42)
    assert stored.account == "acme" and stored.repositories == ["acme/api", "acme/web"]
    assert stored.repository_selection == "selected" and stored.created_by == "admin@example.com"
    # The state is single-use.
    with pytest.raises(IntegrationConfigError, match="expired or was not issued"):
        await integ.complete_setup(installation_id="42", setup_action="install", state=state)


async def test_setup_callback_refuses_forged_expired_and_foreign_installs():
    now = [1_000_000.0]
    integ, _, _ = integration(clock=lambda: now[0])
    await integ.save({"app_id": "1234", "app_slug": "carrier-test", "kms_key_version": KMS_VERSION,
                      "webhook_secret": {"value": WEBHOOK_SECRET}}, actor=None)
    state = await _state_of(integ)
    payload, _, sig = state.partition(".")
    with pytest.raises(IntegrationConfigError):
        await integ.complete_setup(installation_id="42", setup_action="install", state=f"{payload}.{'A' * len(sig)}")
    with pytest.raises(IntegrationConfigError):
        await integ.complete_setup(installation_id="42", setup_action="install", state=None)
    # An installation of another App (GitHub answers 404 to our App JWT).
    with pytest.raises(IntegrationConfigError, match="does not belong"):
        await integ.complete_setup(installation_id="999", setup_action="install", state=await _state_of(integ))
    now[0] += 3601
    with pytest.raises(IntegrationConfigError, match="expired"):
        await integ.complete_setup(installation_id="42", setup_action="install", state=state)
    assert await integ.installations.list_all() == []


async def test_setup_update_refreshes_known_installation_without_state():
    integ, app_api, _ = await configured()
    app_api.repos[42] = ["acme/api", "acme/new"]
    result = await integ.complete_setup(installation_id="42", setup_action="update", state=None)
    assert result["status"] == "updated"
    assert (await integ.installations.get(42)).repositories == ["acme/api", "acme/new"]
    with pytest.raises(IntegrationConfigError):  # unknown installation: needs a state
        await integ.complete_setup(installation_id="43", setup_action="update", state=None)
    assert await integ.complete_setup(installation_id=None, setup_action="request", state=None) == {"status": "requested"}


async def test_oauth_check_refuses_a_user_who_cannot_see_the_installation():
    seen = []

    async def checker(cfg, code, inst_id):
        seen.append((code, inst_id))
        return False

    integ, _, _ = integration(oauth_checker=checker)
    await integ.save({"app_id": "1234", "app_slug": "carrier-test", "kms_key_version": KMS_VERSION,
                      "client_id": "Iv1.x", "client_secret": {"value": CLIENT_SECRET},
                      "webhook_secret": {"value": WEBHOOK_SECRET}}, actor=None)
    with pytest.raises(IntegrationConfigError, match="cannot see"):
        await integ.complete_setup(installation_id="42", setup_action="install", state=await _state_of(integ), code="c0de")
    assert seen == [("c0de", 42)] and await integ.installations.get(42) is None


async def test_install_url_needs_slug_and_webhook_secret():
    integ, _, _ = integration()
    await integ.save({"app_id": "1234", "kms_key_version": KMS_VERSION}, actor=None)
    with pytest.raises(IntegrationConfigError, match="slug"):
        await integ.install_url(actor=None)
    await integ.save({"app_slug": "carrier-test"}, actor=None)
    with pytest.raises(IntegrationConfigError, match="webhook secret"):
        await integ.install_url(actor=None)


# ── keeping installations in sync ────────────────────────────────────────────

async def test_installation_webhooks_keep_the_stored_state_in_sync():
    integ, _, _ = await configured()
    inst = {"id": 42, "account": {"login": "acme", "type": "Organization"}, "repository_selection": "selected"}
    assert await integ.sync_from_event("installation_repositories", {
        "action": "added", "installation": inst, "repository_selection": "selected",
        "repositories_added": [{"full_name": "acme/web"}], "repositories_removed": [],
    }) == "repositories_added"
    assert (await integ.installations.get(42)).repositories == ["acme/api", "acme/web"]
    await integ.sync_from_event("installation_repositories", {
        "action": "removed", "installation": inst, "repositories_removed": [{"full_name": "acme/api"}],
    })
    assert (await integ.installations.get(42)).repositories == ["acme/web"]
    await integ.sync_from_event("installation", {"action": "suspend", "installation": {**inst, "suspended_at": "2026-12-16T00:00:00Z"}})
    assert (await integ.installations.get(42)).suspended is True
    await integ.sync_from_event("installation", {"action": "unsuspend", "installation": inst})
    assert (await integ.installations.get(42)).suspended is False
    assert await integ.sync_from_event("installation", {"action": "deleted", "installation": inst}) == "deleted"
    assert await integ.installations.get(42) is None


async def test_unknown_installation_is_not_added_by_a_webhook():
    integ, _, _ = await configured()
    result = await integ.sync_from_event("installation", {
        "action": "created", "installation": {"id": 77, "account": {"login": "stranger"}}, "repositories": [],
    })
    assert result == "unknown_installation" and await integ.installations.get(77) is None


async def test_remove_installation():
    integ, _, _ = await configured()
    assert await integ.remove_installation(42) and not await integ.remove_installation(42)
    assert await integ.list_installations() == []


# ── installation tokens ──────────────────────────────────────────────────────

async def test_tokens_are_cached_per_installation_until_shortly_before_expiry():
    now = [1_000_000.0]
    minted: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        minted.append(request.url.path)
        return httpx.Response(201, json={"token": f"ghs_{len(minted)}", "expires_at": "1970-01-12T14:46:40Z"})

    async def signer(key_version, digest):
        return b"sig"

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    p = GitHubAppTokenProvider("1", None, KMS_VERSION, signer=signer, http=http, clock=lambda: now[0],
                               require_installation=False)
    assert await p.installation_token(installation_id=42) == "ghs_1"
    assert await p.installation_token(installation_id=42) == "ghs_1"
    assert await p.installation_token(installation_id=43) == "ghs_2"
    assert minted == ["/app/installations/42/access_tokens", "/app/installations/43/access_tokens"]
    now[0] += 3600 - 299  # inside the five-minute refresh window (expiry is now + 3600)
    assert await p.installation_token(installation_id=42) == "ghs_3"
    with pytest.raises(Exception, match="no GitHub App installation"):
        await p.installation_token()


async def test_integration_reuses_one_provider_so_tokens_stay_cached():
    integ, _, _ = await configured()
    first = await integ.provider()
    assert await integ.provider() is first
    await integ.save({"kms_key_version": KMS_VERSION + "0"}, actor=None)
    assert await integ.provider() is not first


async def test_rest_client_retries_once_on_401_and_never_logs_the_token(caplog):
    tokens = iter(["ghs_stale_token", "ghs_fresh_token"])
    seen: list[str] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/access_tokens"):
            return httpx.Response(201, json={"token": next(tokens), "expires_at": "2099-01-01T00:00:00Z"})
        seen.append(request.headers["authorization"])
        if request.headers["authorization"] == "Bearer ghs_stale_token":
            return httpx.Response(401, json={"message": "Bad credentials"})
        return httpx.Response(200, json={"number": 7, "title": "t"})

    async def signer(key_version, digest):
        return b"sig"

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    provider = GitHubAppTokenProvider("1", None, KMS_VERSION, signer=signer, http=http, require_installation=False)
    client = GitHubRestClient(provider, 42)
    with caplog.at_level(logging.DEBUG):
        pr = await client.get_pull("acme/api", 7)
    assert pr["number"] == 7
    assert seen == ["Bearer ghs_stale_token", "Bearer ghs_fresh_token"]
    assert "ghs_stale_token" not in caplog.text and "ghs_fresh_token" not in caplog.text


async def test_pem_signer_produces_a_jwt_github_can_verify():
    provider = GitHubAppTokenProvider("1234", None, None, signer=pem_signer(PEM), require_installation=False)
    token = await provider.app_jwt()
    claims = jwt.decode(token, _RSA.public_key(), algorithms=["RS256"])
    assert claims["iss"] == "1234" and claims["exp"] - claims["iat"] <= 600


# ── tokens for the broker, agent env and MCP client (effective App) ──────────


@pytest.fixture
def mint(monkeypatch):
    """GitHub's access_tokens endpoint and a signer that needs no KMS: the
    installation each token was minted in, and the body sent."""
    minted: list[tuple[str, dict | None]] = []

    def handler(request: httpx.Request) -> httpx.Response:
        if request.method == "GET":
            # GET /app/installations/{id}: the installation's permissions,
            # which narrowed requests are clipped to. Not known here.
            return httpx.Response(404)
        inst = request.url.path.split("/")[-2]
        minted.append((inst, json.loads(request.content) if request.content else None))
        return httpx.Response(201, json={"token": f"ghs_inst{inst}_{len(minted)}", "expires_at": "2099-01-01T00:00:00Z"})

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))

    async def kms_sign(self, digest):
        return b"sig"

    monkeypatch.setattr(GitHubAppTokenProvider, "http_client", lambda self: (http, False))
    monkeypatch.setattr(GitHubAppTokenProvider, "_sign", kms_sign)
    return minted


async def _two_installations():
    integ, _, _ = await configured()
    await integ.installations.upsert(43, {"account": "Other-Org", "repositories": ["other-org/x"], "suspended": False})
    return integ


async def test_token_from_ui_manifest_app_without_env(mint):
    """The one-click App (PEM key stored KMS-encrypted, no GITHUB_APP_* env)
    mints for the only connected installation."""
    integ, _, _ = integration()
    await integ.save({"app_id": "1234", "app_slug": "carrier-test", "private_key": {"value": PEM},
                      "webhook_secret": {"value": WEBHOOK_SECRET}}, actor=None)
    assert not await integ.tokens_configured()  # no installation connected yet
    await integ.installations.upsert(42, {"account": "acme", "suspended": False})
    assert await integ.tokens_configured()
    token = await integ.installation_token(["acme/api"], {"contents": "write"})
    assert token == "ghs_inst42_1"
    assert mint == [("42", {"repositories": ["api"], "permissions": {"contents": "write"}})]
    assert "ghs_inst42_1" not in get_secret_masker().mask_text("x ghs_inst42_1 y")
    # Cached: a second call mints nothing.
    assert await integ.installation_token(["acme/api"], {"contents": "write"}) == token and len(mint) == 1


async def test_installation_is_chosen_by_repository_owner(mint):
    integ = await _two_installations()
    assert await integ.installation_token(["other-org/x"]) == "ghs_inst43_1"
    assert await integ.installation_token(["ACME/api", "web"]) == "ghs_inst42_2"
    with pytest.raises(GitHubAppError, match="several owners"):
        await integ.installation_token(["acme/api", "other-org/x"])
    with pytest.raises(GitHubAppError, match="'stranger' is connected"):
        await integ.installation_token(["stranger/repo"])
    # No repositories and two installations: ambiguous, never a guess.
    with pytest.raises(GitHubAppError, match="2 GitHub App installations"):
        await integ.installation_token()
    assert [m[0] for m in mint] == ["43", "42"]


async def test_suspended_or_removed_installation_gets_no_token(mint):
    integ = await _two_installations()
    await integ.installations.upsert(43, {"suspended": True})
    with pytest.raises(GitHubAppError, match="suspended"):
        await integ.installation_token(["other-org/x"])
    # Only one active installation left: the default without repositories.
    assert await integ.installation_token() == "ghs_inst42_1"
    await integ.remove_installation(42)
    with pytest.raises(GitHubAppError, match="no GitHub App installation is connected"):
        await integ.installation_token()
    assert not await integ.tokens_configured()
    assert [m[0] for m in mint] == ["42"]


async def test_env_app_keeps_its_default_installation(mint):
    """A deployment-only App (GITHUB_APP_*) works as before: the configured
    installation, connected in carrier or not."""
    integ, _, _ = integration(_env_settings().model_copy(update={"github_app_installation_id": "456"}))
    assert await integ.tokens_configured()
    assert await integ.installation_token() == "ghs_inst456_1"
    assert await integ.installation_token(["acme/api"]) == "ghs_inst456_2"
    # A connected installation on the repositories' owner wins.
    await integ.installations.upsert(42, {"account": "acme", "suspended": False})
    assert await integ.installation_token(["acme/api"]) == "ghs_inst42_3"
    # The env default does not carry over to an App saved in the UI.
    await integ.save({"app_id": "888", "webhook_secret": {"value": "ui-secret"}}, actor=None)
    assert await integ.installation_token() == "ghs_inst42_4"


async def test_ui_settings_change_switches_the_token_source(mint):
    integ, _, _ = await configured()
    assert await integ.installation_token() == "ghs_inst42_1"
    await integ.save({"kms_key_version": KMS_VERSION + "0"}, actor=None)
    # New key: new provider, so the old cached token is not reused.
    assert await integ.installation_token() == "ghs_inst42_2"
    await integ.delete()
    assert not await integ.tokens_configured()
    with pytest.raises(GitHubAppError, match="not configured"):
        await integ.installation_token()


async def test_invalidate_token_drops_the_cached_one(mint):
    integ, _, _ = await configured()
    assert await integ.installation_token(["acme/api"]) == "ghs_inst42_1"
    await integ.invalidate_token(["acme/api"])
    assert await integ.installation_token(["acme/api"]) == "ghs_inst42_2"
    await integ.invalidate_token(["a/b", "c/d"])  # unresolvable: ignored
