"""Team brains: a team's own gbrain (UI override, else GBRAIN_TEAMS), the
workflow's team carried by the grant to /mcp/brain, the brains list, and
userinfo claim enrichment."""
from __future__ import annotations

import json
from datetime import datetime
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from fastapi import HTTPException

from app.api.mcp.brain_server import build_brain_mcp, set_current_brain_grant
from app.api.routes import integrations as routes
from app.core.config import Settings
from app.domain.models.agent_definition import AgentDefinition
from app.infrastructure.auth.auth_service import AuthService
from app.infrastructure.auth.authorization import Subject, _current_subject, set_current_subject
from app.infrastructure.auth.brain_grant import BrainGrant, verify_brain_grant
from app.infrastructure.brain import integration as brain_integration
from app.infrastructure.brain.gbrain_client import BrainStatus
from app.infrastructure.brain.integration import (
    GbrainIntegration,
    InMemoryTeamBrainStores,
    team_env_entry,
)
from app.infrastructure.integration_settings import InMemoryIntegrationSettingsStore
from app.steps.agent_executor import _build_agent_config, _effective_brain_namespace

KMS = "projects/p/locations/l/keyRings/r/cryptoKeys/k"
INTERNAL = "gbrain"
GLOBAL_URL = "http://gbrain:3131/mcp"
PERSONAL = {"url": "http://gbrain:3131/mcp", "api_key": "key-personal", "write_namespace": "carrier"}
SC = {"url": "http://gbrain:3131/mcp", "api_key": "key-sc", "write_namespace": "carrier/sc"}


def _fake_kms():
    async def encrypt(key: str, data: bytes, aad: bytes) -> bytes:
        return json.dumps({"k": key, "aad": aad.decode(), "d": data[::-1].decode()}).encode()

    async def decrypt(key: str, data: bytes, aad: bytes) -> bytes:
        blob = json.loads(data)
        if blob["k"] != key or blob["aad"] != aad.decode():
            raise PermissionError("bad aad")
        return blob["d"][::-1].encode()

    return encrypt, decrypt


def _settings(global_brain: bool = False, teams: dict | None = None, **kw) -> Settings:
    base: dict = dict(
        mcp_datasources_enabled=False, GBRAIN_URL="", GBRAIN_API_KEY="",
        INTEGRATION_SECRET_KMS_KEY=KMS, EGRESS_ALLOWED_INTERNAL_HOSTS=INTERNAL,
        BRAIN_GRANT_SIGNING_KEY="signing-key", GBRAIN_TEAMS=json.dumps(teams or {}),
    )
    if global_brain:
        base.update(GBRAIN_URL=GLOBAL_URL, GBRAIN_API_KEY="key-global")
    base.update(kw)
    return Settings(**base)


class _Teams:
    def __init__(self, *teams: tuple[str, str]) -> None:
        self.teams = {tid: SimpleNamespace(id=tid, name=name) for tid, name in teams}

    async def get_team(self, team_id):
        return self.teams.get(team_id)

    async def list_teams(self):
        return list(self.teams.values())


def _client_for(statuses: dict[str, str] | None = None):
    """A client factory whose clients remember their key and report a status per key."""
    statuses = statuses or {}

    def factory(cfg):
        client = MagicMock()
        client.api_key = cfg.api_key
        client.status = AsyncMock(return_value=BrainStatus(statuses.get(cfg.api_key, "ok")))
        client.call_tool = AsyncMock(return_value={"key": cfg.api_key})
        return client

    return factory


def _integration(settings: Settings, *, statuses=None, teams=(("t-p", "Personal"), ("t-sc", "SupplyCommander"))):
    enc, dec = _fake_kms()
    stores = InMemoryTeamBrainStores()
    integ = GbrainIntegration(
        settings, InMemoryIntegrationSettingsStore(), encrypt=enc, decrypt=dec,
        client_factory=_client_for(statuses), team_stores=stores, team_directory=_Teams(*teams),
    )
    return integ, stores


# ── GBRAIN_TEAMS ─────────────────────────────────────────────────────────────

def test_team_entry_matches_by_id_then_name_and_skips_bad_entries():
    s = _settings(teams={"t-p": PERSONAL, "SupplyCommander": SC, "Broken": {"api_key": "x"}})
    assert team_env_entry(s, "t-p", "renamed")["api_key"] == "key-personal"
    assert team_env_entry(s, "t-sc", "SupplyCommander")["write_namespace"] == "carrier/sc"
    assert team_env_entry(s, "t-x", "Other") is None
    assert team_env_entry(s, "t-b", "Broken") is None


def test_gbrain_teams_is_never_forwarded_to_agents():
    from app.core.config import _SYSTEM_ONLY_ALIASES

    assert "GBRAIN_TEAMS" in _SYSTEM_ONLY_ALIASES


# ── resolution ───────────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_team_with_own_brain_uses_it_others_fall_back_to_global():
    integ, _ = _integration(_settings(global_brain=True, teams={"Personal": PERSONAL}))
    assert (await (await integ.resolve("t-p")).config()).api_key == "key-personal"
    assert (await integ.resolve("t-sc")) is integ
    assert (await integ.resolve(None)) is integ
    assert (await integ.resolve("unknown-team")) is integ


@pytest.mark.asyncio
async def test_team_ui_override_wins_over_its_deployment_entry_and_is_bound_to_the_team():
    integ, stores = _integration(_settings(teams={"Personal": PERSONAL}))
    team = await integ.team("t-p")
    view = await team.describe()
    assert view["source"] == "env" and view["team_name"] == "Personal" and not view["inherits_global"]
    assert view["api_key"] == "deployment" and "key-personal" not in json.dumps(view, default=str)

    await team.save({"api_key": {"value": "key-ui"}}, actor="admin")
    assert (await team.config()).api_key == "key-ui"
    # Non-secret fields started from the deployment entry.
    assert (await team.config()).url == PERSONAL["url"]
    # The ciphertext does not decrypt under another team.
    other = await integ.team("t-sc")
    stores.store("t-sc").doc = dict(stores.store("t-p").doc)
    other.invalidate()
    assert (await other.status())["status"] == "unavailable"

    await team.delete()
    assert (await team.config()).api_key == "key-personal"


@pytest.mark.asyncio
async def test_team_without_brain_inherits_global():
    integ, _ = _integration(_settings(global_brain=True))
    view = await (await integ.team("t-sc")).describe()
    assert view["inherits_global"] and view["source"] is None and not view["configured"]


@pytest.mark.asyncio
async def test_any_configured_counts_team_brains():
    integ, stores = _integration(_settings())
    assert not await integ.any_configured()
    integ2, _ = _integration(_settings(teams={"Personal": PERSONAL}))
    assert await integ2.any_configured()
    await (await integ.team("t-sc")).save({"url": "https://b.example.com/mcp", "api_key": {}}, actor=None)
    assert await integ.any_configured()


# ── brains list ──────────────────────────────────────────────────────────────

@pytest.mark.asyncio
async def test_brains_lists_configured_brains_with_status():
    integ, _ = _integration(
        _settings(global_brain=True, teams={"Personal": PERSONAL, "SupplyCommander": SC}),
        statuses={"key-sc": "unavailable"},
    )
    every = {b["id"]: b for b in await integ.brains(team_ids=None)}
    assert set(every) == {"global", "t-p", "t-sc"}
    assert every["global"]["name"] == "Default" and every["global"]["scope"] == "global"
    assert every["t-p"]["status"] == "ok" and every["t-p"]["name"] == "Personal"
    assert every["t-sc"]["status"] == "unavailable" and every["t-sc"]["write_namespace"] == "carrier/sc"
    assert "key-" not in json.dumps(every)

    mine = await integ.brains(team_ids=["t-p"])
    assert {b["id"] for b in mine} == {"global", "t-p"}
    assert await integ.brains(team_ids=[]) == [every["global"]]


@pytest.mark.asyncio
async def test_brains_route_scopes_by_subject():
    integ, _ = _integration(_settings(teams={"Personal": PERSONAL, "SupplyCommander": SC}))
    container = SimpleNamespace(brain=integ)
    token = set_current_subject(Subject(id="u1", is_super_admin=False, team_id="t-sc"))
    try:
        body = await routes.list_gbrain_brains(container)
        assert [b["id"] for b in body["brains"]] == ["t-sc"] and body["can_configure"] is False
        with pytest.raises(HTTPException) as exc:
            await routes.get_team_gbrain_settings("t-sc", container)
        assert exc.value.status_code == 403
    finally:
        _current_subject.reset(token)
    token = set_current_subject(Subject(id="admin", is_super_admin=True))
    try:
        body = await routes.list_gbrain_brains(container)
        assert {b["id"] for b in body["brains"]} == {"t-p", "t-sc"} and body["can_configure"]
    finally:
        _current_subject.reset(token)


@pytest.mark.asyncio
async def test_team_settings_routes(monkeypatch):
    from app.application import teams as teams_app

    integ, _ = _integration(_settings())
    container = SimpleNamespace(brain=integ)
    monkeypatch.setattr(teams_app, "directory_of", lambda _c: integ._team_directory)
    with pytest.raises(HTTPException) as exc:
        await routes.get_team_gbrain_settings("nope", container)
    assert exc.value.status_code == 404
    saved = await routes.put_team_gbrain_settings(
        "t-p", routes.GbrainSettingsRequest(url="https://p.example.com/mcp", api_key=routes.SecretInput(value="k")),
        container,
    )
    assert saved["source"] == "ui" and saved["team_id"] == "t-p" and "\"k\"" not in json.dumps(saved, default=str)
    assert (await routes.delete_team_gbrain_settings("t-p", container)).status_code == 204
    assert (await routes.get_team_gbrain_settings("t-p", container))["inherits_global"]


# ── agents and /mcp/brain ────────────────────────────────────────────────────

def test_grant_carries_the_workflow_team():
    agent = AgentDefinition(id="w", name="W", default_runtime="k8s", brain_access="write")
    s = _settings(MCP_INTEGRATIONS="", AGENT_CALLBACK_URL="http://carrier:8000")
    cfg = _build_agent_config(
        agent, s, run_id="r", workflow_id="wf", workflow_brain_access="write",
        brain_namespace="carrier/sc", workflow_team_id="t-sc",
    )
    entry = next(m for m in cfg["mcp_servers"] if m["name"] == "brain")
    grant = verify_brain_grant(entry["api_key"], "signing-key")
    assert grant is not None and grant.team_id == "t-sc"
    assert "`carrier/sc/`" in cfg["system_prompt"]


def test_grant_without_team_field_still_verifies():
    from app.infrastructure.auth._signed_token import sign_payload

    token = sign_payload("brg1", {"version": 1, "run_id": "r", "access": "read", "expires_at": 4102444800}, "k")
    grant = verify_brain_grant(token, "k")
    assert grant is not None and grant.team_id == ""


@pytest.mark.asyncio
async def test_effective_namespace_follows_team():
    integ, _ = _integration(_settings(global_brain=True, teams={"SupplyCommander": SC}))
    previous = brain_integration.get_current()
    brain_integration.set_current(integ)
    try:
        assert await _effective_brain_namespace("t-sc") == "carrier/sc"
        assert await _effective_brain_namespace("t-p") == "carrier"
        assert await _effective_brain_namespace(None) == "carrier"
    finally:
        brain_integration.set_current(previous)


@pytest.mark.asyncio
async def test_mcp_brain_calls_the_grant_teams_brain():
    integ, _ = _integration(_settings(global_brain=True, teams={"Personal": PERSONAL, "SupplyCommander": SC}))
    container = SimpleNamespace(brain=integ)
    seen: list[str | None] = []

    async def namespace(team_id=None):
        seen.append(team_id)
        return await (await integ.resolve(team_id)).write_namespace()

    mcp = build_brain_mcp(lambda: container, write_namespace=namespace)
    for team, key in (("t-sc", "key-sc"), ("t-p", "key-personal"), ("", "key-global")):
        set_current_brain_grant(BrainGrant(run_id="r", team_id=team, access="write", expires_at=4102444800))
        try:
            await mcp.call_tool("brain_search", {"query": "x"})
            client = await (await integ.resolve(team or None)).client()
            assert client.api_key == key
            client.call_tool.assert_awaited()
            await mcp.call_tool("brain_put_page", {"slug": "notes/a", "content": "c", "reason": "r"})
        finally:
            set_current_brain_grant(None)
    assert seen == ["t-sc", "t-p", None]


# ── userinfo claims ──────────────────────────────────────────────────────────

def _userinfo_client(status=200, payload=None, exc=None):
    resp = MagicMock(status_code=status)
    resp.json = MagicMock(return_value=payload or {})
    client = AsyncMock()
    client.__aenter__ = AsyncMock(return_value=client)
    client.__aexit__ = AsyncMock(return_value=False)
    client.get = AsyncMock(side_effect=exc) if exc else AsyncMock(return_value=resp)
    return client


@pytest.mark.asyncio
async def test_userinfo_claims_added_never_replacing_token_claims():
    svc = AuthService("https://idp/jwks", issuer="https://idp", userinfo_url="https://idp/api/oidc/userinfo",
                      userinfo_claims=True)
    claims = {"sub": "u1", "aud": ["c"], "iss": "https://idp", "exp": 1}
    client = _userinfo_client(payload={"sub": "u1", "groups": ["carrier"], "email": "a@b", "aud": "evil", "exp": 9})
    with patch("httpx.AsyncClient", return_value=client):
        out = await svc._with_userinfo("tok", claims)
        again = await svc._with_userinfo("tok", claims)
    assert out["groups"] == ["carrier"] and out["email"] == "a@b"
    assert out["aud"] == ["c"] and out["exp"] == 1
    assert again == out and client.get.await_count == 1
    client.get.assert_awaited_with("https://idp/api/oidc/userinfo", headers={"Authorization": "Bearer tok"})


@pytest.mark.asyncio
@pytest.mark.parametrize("client", [
    _userinfo_client(status=401),
    _userinfo_client(payload={"sub": "someone-else", "groups": ["admins"]}),
    _userinfo_client(exc=OSError("down")),
])
async def test_userinfo_failure_keeps_token_claims(client):
    svc = AuthService("https://idp/jwks", issuer="https://idp", userinfo_url="https://idp/ui", userinfo_claims=True)
    claims = {"sub": "u1"}
    with patch("httpx.AsyncClient", return_value=client):
        assert await svc._with_userinfo("tok", claims) == claims


def test_userinfo_url_defaults_to_zitadel_path():
    assert AuthService("j", issuer="https://idp/")._userinfo_url == "https://idp/oidc/v1/userinfo"
    assert AuthService("j", issuer="https://idp", userinfo_url="https://x/u")._userinfo_url == "https://x/u"
    assert isinstance(datetime.now(), datetime)
