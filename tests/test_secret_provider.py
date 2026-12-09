"""SECRETS_SOURCE=gsm: secrets read at time of use, cached with a TTL, never in env."""
from __future__ import annotations

import os

import pytest

from app.core.config import Settings
from app.core.secrets import SecretProvider, SecretUnavailable, parse_ref


class _Clock:
    def __init__(self) -> None:
        self.now = 1000.0

    def __call__(self) -> float:
        return self.now


def _provider(values: dict[str, str], clock: _Clock | None = None, **kw) -> tuple[SecretProvider, list[str]]:
    calls: list[str] = []

    def fetch(version: str) -> str:
        calls.append(version)
        if version not in values:
            raise RuntimeError("HTTP 403")
        return values[version]

    p = SecretProvider(
        source="gsm", project="proj", fetcher=fetch, clock=clock or _Clock(),
        environ={}, **kw,
    )
    return p, calls


def test_parse_ref_forms():
    assert parse_ref("s", "p") == ("projects/p/secrets/s/versions/latest", None)
    assert parse_ref("s#key@3", "p") == ("projects/p/secrets/s/versions/3", "key")
    assert parse_ref("s@3", "p") == ("projects/p/secrets/s/versions/3", None)
    assert parse_ref("projects/x/secrets/y", None) == ("projects/x/secrets/y/versions/latest", None)
    assert parse_ref("projects/x/secrets/y/versions/2#k", None) == ("projects/x/secrets/y/versions/2", "k")
    with pytest.raises(ValueError):
        parse_ref("s", None)


def test_ttl_cache_and_refresh():
    clock = _Clock()
    values = {"projects/proj/secrets/tok/versions/latest": "v1\n"}
    p, calls = _provider(values, clock, refs={"TOKEN": "tok"}, ttl_seconds=60)
    assert p.get("TOKEN") == "v1"          # stripped
    assert p.get("TOKEN") == "v1"
    assert len(calls) == 1                  # cached
    values["projects/proj/secrets/tok/versions/latest"] = "v2"
    clock.now += 61
    assert p.get("TOKEN") == "v2"           # re-read after the TTL
    assert len(calls) == 2


def test_stale_value_kept_when_refresh_fails():
    clock = _Clock()
    values = {"projects/proj/secrets/tok/versions/latest": "v1"}
    p, _ = _provider(values, clock, refs={"TOKEN": "tok"}, ttl_seconds=10)
    assert p.get("TOKEN") == "v1"
    values.clear()
    clock.now += 11
    assert p.get("TOKEN") == "v1"


def test_unreadable_secret_without_cache():
    p, _ = _provider({}, refs={"TOKEN": "tok"})
    assert p.get("TOKEN") is None
    with pytest.raises(SecretUnavailable):
        p.get("TOKEN", required=True)


def test_json_property():
    values = {"projects/proj/secrets/sa/versions/latest": '{"key": "PEM", "keyId": "k1"}'}
    p, _ = _provider(values, refs={"PK": "sa#key", "KID": "sa#keyId", "BAD": "sa#nope"})
    assert p.get("PK") == "PEM"
    assert p.get("KID") == "k1"
    assert p.get("BAD") is None


def test_unmanaged_names_fall_back_to_environment():
    p = SecretProvider(source="gsm", refs={"A_TOKEN": "a"}, project="p",
                       fetcher=lambda v: "x", environ={"JIRA_URL": "https://j"})
    assert p.get("JIRA_URL") == "https://j"
    env = SecretProvider(source="env", refs={"A_TOKEN": "a"}, environ={"A_TOKEN": "fromenv"})
    assert not env.is_managed("A_TOKEN")
    assert env.get("A_TOKEN") == "fromenv"


def test_listener_sees_values_and_env_untouched(monkeypatch):
    seen: list[str] = []
    p, _ = _provider({"projects/proj/secrets/t/versions/latest": "sekrit"}, refs={"T_TOKEN": "t"})
    p.add_listener(seen.append)
    before = dict(os.environ)
    assert p.get("T_TOKEN") == "sekrit"
    assert seen == ["sekrit"]
    assert dict(os.environ) == before
    assert "sekrit" not in os.environ.values()


async def test_aget_uses_cache():
    p, calls = _provider({"projects/proj/secrets/t/versions/latest": "v"}, refs={"T": "t"})
    assert await p.aget("T") == "v"
    assert await p.aget("T") == "v"
    assert len(calls) == 1


# ── Settings integration ──────────────────────────────────────────────────


def _gsm_settings(monkeypatch, refs: dict[str, str], values: dict[str, str], **extra) -> Settings:
    import json

    s = Settings(SECRETS_SOURCE="gsm", SECRET_REFS=json.dumps(refs), SECRETS_GSM_PROJECT="p", **extra)
    s.secret_provider()._fetcher = lambda v: values[v]
    return s


def test_settings_fields_read_from_gsm_not_env(monkeypatch):
    monkeypatch.setenv("SLACK_BOT_TOKEN", "stale-env-value")
    s = _gsm_settings(
        monkeypatch, {"SLACK_BOT_TOKEN": "slack"},
        {"projects/p/secrets/slack/versions/latest": "from-gsm"},
    )
    assert s.slack_bot_token == "from-gsm"
    assert os.environ["SLACK_BOT_TOKEN"] == "stale-env-value"  # untouched, unused


def test_settings_unreadable_managed_secret_is_empty_not_env(monkeypatch):
    monkeypatch.setenv("SLACK_BOT_TOKEN", "stale-env-value")
    s = Settings(SECRETS_SOURCE="gsm", SECRET_REFS='{"SLACK_BOT_TOKEN": "slack"}', SECRETS_GSM_PROJECT="p")

    def boom(_v):
        raise RuntimeError("403")

    s.secret_provider()._fetcher = boom
    assert s.slack_bot_token == ""


def test_llm_and_mcp_keys_resolve_through_provider(monkeypatch):
    import app.core.config as cfg

    s = _gsm_settings(
        monkeypatch, {"ANTHROPIC_API_KEY": "anth", "GH_MCP": "gh"},
        {"projects/p/secrets/anth/versions/latest": "a-key", "projects/p/secrets/gh/versions/latest": "g-key"},
        LLM_INTEGRATIONS='[{"name": "anthropic", "base_url": "https://api.anthropic.com/v1", "default_model": "m"}]',
        MCP_INTEGRATIONS='[{"name": "github", "url": "https://mcp.example/", "api_key_env": "GH_MCP"}]',
    )
    monkeypatch.setattr(cfg, "get_settings", lambda: s)
    assert s.get_llm_integrations()[0].resolved_api_key() == "a-key"
    gh = [i for i in s.get_mcp_integrations() if i.name == "github"][0]
    assert gh.resolved_api_key() == "g-key"
    assert "ANTHROPIC_API_KEY" in s.forwardable_config_names()


def test_mongo_uri_from_gsm_and_required(monkeypatch):
    s = _gsm_settings(monkeypatch, {"MONGODB_URI": "mongo"},
                      {"projects/p/secrets/mongo/versions/latest": "mongodb://u:pw@h/db"})
    assert s.resolved_mongodb_uri() == "mongodb://u:pw@h/db"
    broken = Settings(SECRETS_SOURCE="gsm", SECRET_REFS='{"MONGODB_URI": "mongo"}', SECRETS_GSM_PROJECT="p")
    broken.secret_provider()._fetcher = lambda v: (_ for _ in ()).throw(RuntimeError("403"))
    with pytest.raises(SecretUnavailable):
        broken.resolved_mongodb_uri()


@pytest.mark.parametrize("uri,expected_prefix", [
    ("mongodb+srv://c.example.net/db", "mongodb+srv://c.example.net/db?"),
    ("mongodb+srv://c.example.net", "mongodb+srv://c.example.net/?"),
    ("mongodb+srv://c.example.net/?retryWrites=true", "mongodb+srv://c.example.net/?retryWrites=true&"),
])
def test_mongo_gcp_oidc_uri(uri, expected_prefix):
    s = Settings(MONGODB_URI=uri, MONGODB_AUTH="gcp-oidc", MONGODB_OIDC_AUDIENCE="aud-1")
    out = s.resolved_mongodb_uri()
    assert out.startswith(expected_prefix)
    assert out.endswith("authMechanism=MONGODB-OIDC&authMechanismProperties=ENVIRONMENT:gcp,TOKEN_RESOURCE:aud-1")


def test_mongo_gcp_oidc_refuses_password_and_missing_audience():
    with pytest.raises(ValueError):
        Settings(MONGODB_URI="mongodb://u:pw@h/db", MONGODB_AUTH="gcp-oidc",
                 MONGODB_OIDC_AUDIENCE="a").resolved_mongodb_uri()
    with pytest.raises(ValueError):
        Settings(MONGODB_URI="mongodb://h/db", MONGODB_AUTH="gcp-oidc").resolved_mongodb_uri()


def test_default_is_env_mode(monkeypatch):
    monkeypatch.setenv("SLACK_BOT_TOKEN", "env-token")
    s = Settings()
    assert s.secret_provider().source == "env"
    assert s.slack_bot_token == "env-token"
